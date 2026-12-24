//! What an administrator has chosen in the dashboard, on top of `pbx.yaml`.
//!
//! `pbx.yaml` stays as its author wrote it. Choices made in the dashboard are kept apart, in
//! `{data_dir}/settings.yaml`, and win over it; taking one back brings the file's value, or the
//! default, into force again. They are read when CommOS starts. Whatever is wrong with that file must
//! never keep the phones from working, so then it is left out and `pbx.yaml` alone is used.
//!
//! Only what is listed in [`KNOWN`] can be chosen there: not where the database is or which port the
//! dashboard is on, with which somebody could lock themselves out.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use serde_yaml::Value as Yaml;

use crate::config::{Config, ConfigError};
use crate::control::{flow, onboarding};
use crate::files::write_private;

#[derive(Clone, Copy)]
enum Kind {
    Flag,
    Whole(u64, u64),
    OneOf(&'static [&'static str]),
    /// A single line.
    Text,
    Email,
    Host,
    /// A name only, with a dot in it.
    Name,
    Address,
    /// An address and port to listen on, or nothing for not at all.
    Listen,
    Country,
    Zone,
    Numbers,
    /// Extension → email addresses.
    Mailboxes,
    Folder,
    /// Kept in a file of its own. The numbers are its shortest and longest length.
    Secret(usize, usize),
}
use Kind::*;

const KNOWN: &[(&str, Kind)] = &[
    ("no_answer_rings", Whole(1, 20)),
    ("voicemail_enabled", Flag),
    ("on_decline", OneOf(&["announce", "voicemail", "busy"])),
    ("music_on_hold", Flag),
    ("default_country_code", Country),
    ("allow_international", Flag),
    ("max_concurrent_calls", Whole(1, 10_000)),
    ("emergency_numbers", Numbers),
    ("record_calls", Flag),
    ("recordings_keep_days", Whole(1, 36_500)),
    ("recordings_min_free_mb", Whole(0, 10_000_000)),
    ("recordings_dir", Folder),
    ("timezone", Zone),
    ("ntp_server", Host),
    ("phone_admin_password", Secret(6, 32)),
    ("require_sip_auth", Flag),
    ("media_ip", Address),
    ("server_name", Name),
    ("external_ip", Address),
    ("https_listen", Listen),
    ("sips_listen", Listen),
    ("phone_encryption", Flag),
    ("srtp", Flag),
    ("trunk_srtp", Flag),
    ("smtp.host", Host),
    ("smtp.port", Whole(1, 65_535)),
    ("smtp.encryption", OneOf(&["auto", "required", "off"])),
    ("smtp.from", Email),
    ("smtp.username", Text),
    ("smtp.password", Secret(1, 256)),
    ("smtp.mailboxes", Mailboxes),
    ("smtp.attach_audio", Flag),
    ("backup.keep", Whole(0, 365)),
    ("backup.dir", Folder),
    ("backup.recordings", Flag),
    ("backup.password", Secret(8, 256)),
    ("admin_password", Secret(8, 128)),
];

/// What belongs to one box and must not come along in a backup of another.
const OF_THIS_BOX: &[&str] =
    &["media_ip", "server_name", "external_ip", "https_listen", "sips_listen", "recordings_dir", "backup.dir"];

const FILE: &str = "settings.yaml";

/// The choices made, by dotted name. `null` is a choice too: for none, or off.
type Choices = BTreeMap<String, Yaml>;

fn kind(key: &str) -> Option<Kind> {
    KNOWN.iter().find(|(k, _)| *k == key).map(|(_, kind)| *kind)
}

fn is_secret(key: &str) -> bool {
    matches!(kind(key), Some(Secret(..)))
}

fn secret_file(data_dir: &Path, key: &str) -> PathBuf {
    data_dir.join("secrets").join(format!("chosen-{key}"))
}

// --- putting it together -------------------------------------------------------------------------

/// The value of a dotted name, if there is one.
fn at<'a>(all: &'a Yaml, key: &str) -> Option<&'a Yaml> {
    key.split('.').try_fold(all, |v, part| v.get(part))
}

fn put(all: &mut Yaml, key: &str, value: Yaml) {
    let mut place = all;
    for part in key.split('.') {
        if !place.is_mapping() {
            *place = Yaml::Mapping(Default::default());
        }
        place = place.as_mapping_mut().expect("just made").entry(part.into()).or_insert(Yaml::Null);
    }
    *place = value;
}

/// `file` with `choices` over it, and with what neither says filled in from this computer.
fn assemble(file: &Yaml, choices: &Choices, data_dir: &Path) -> Result<Config, String> {
    let mut all = file.clone();
    if !all.is_mapping() {
        all = Yaml::Mapping(Default::default());
    }
    for (key, value) in choices {
        let value = match (is_secret(key), value) {
            (true, Yaml::Null) | (false, _) => value.clone(),
            (true, _) => {
                let mut to = Yaml::Null;
                put(&mut to, "ref_uri", format!("file://{}", secret_file(data_dir, key).display()).into());
                to
            }
        };
        put(&mut all, key, value);
    }
    // Without a server there is no email, whatever else is said about it. `null` stands for "as if it
    // had not been said" where a setting has no such thing as none.
    if all.get("smtp").is_some() && at(&all, "smtp.host").is_none_or(Yaml::is_null) {
        put(&mut all, "smtp", Yaml::Null);
    }
    for section in ["smtp", "backup"] {
        if let Some(m) = all.get_mut(section).and_then(Yaml::as_mapping_mut) {
            m.retain(|_, v| !v.is_null());
        }
    }
    let unsaid = |key: &str| at(&all, key).is_none();
    let (no_address, no_zone, no_https) = (unsaid("media_ip"), unsaid("timezone"), unsaid("https_listen"));
    let mut cfg: Config = serde_yaml::from_value(all).map_err(|e| e.to_string())?;
    if no_address {
        cfg.media_ip = onboarding::primary_host_ip().unwrap_or(cfg.media_ip);
    }
    if no_zone {
        cfg.timezone = jiff::tz::TimeZone::system().iana_name().filter(|n| *n != "Etc/Unknown").map(Into::into);
    }
    if no_https && cfg!(feature = "tls") && ports(&cfg).all(|(_, p)| p != HTTPS.port()) {
        cfg.https_listen = Some(HTTPS);
    }
    Ok(cfg)
}

/// Where the dashboard and web phone are served over HTTPS unless told otherwise.
const HTTPS: SocketAddr = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 8443);

/// The TCP ports in use, besides HTTPS.
fn ports(cfg: &Config) -> impl Iterator<Item = (&'static str, u16)> {
    let sip = cfg.sip_listen.map(|a| ("unencrypted phones", a.port()));
    let sips = cfg.sips_listen.map(|a| ("encrypted phones", a.port()));
    [Some(("this dashboard", cfg.listen.port())), sip, sips].into_iter().flatten()
}

// --- checking ------------------------------------------------------------------------------------

/// Check a value and put it the way it is kept.
fn check(key: &str, kind: Kind, v: &Value) -> Result<Yaml, String> {
    let said = v.as_str().map(str::trim);
    let line = || said.filter(|s| !s.is_empty() && s.len() <= 255 && !s.chars().any(char::is_control));
    let word = || line().filter(|s| !s.contains(char::is_whitespace));
    let none = v.is_null() || said == Some("");
    let can_be_none = !matches!(kind, Flag | OneOf(_) | Country);
    if none && can_be_none && !["no_answer_rings", "recordings_min_free_mb", "smtp.port", "backup.keep", "media_ip", "admin_password"].contains(&key) {
        return Ok(Yaml::Null);
    }
    let ok = |s: &str| Ok(Yaml::from(s));
    match kind {
        Flag => v.as_bool().map(Yaml::from).ok_or("it is either on or off".into()),
        Whole(least, most) => v
            .as_u64()
            .filter(|n| (least..=most).contains(n))
            .map(Yaml::from)
            .ok_or(format!("it must be a whole number from {least} to {most}")),
        OneOf(all) => said.filter(|s| all.contains(s)).map(Yaml::from).ok_or(format!("it must be one of: {}", all.join(", "))),
        Text => line().map(Yaml::from).ok_or("it must be a single line".into()),
        Email => match word().filter(|s| is_email(s)) {
            Some(s) => ok(s),
            None => Err("it must be an email address".into()),
        },
        Host => match word().filter(|s| s.chars().all(|c| c.is_ascii_alphanumeric() || ".-:".contains(c))) {
            Some(s) => ok(s),
            None => Err("it must be a name like time.example.com, or an address like 192.168.1.10".into()),
        },
        Name => match word().map(|s| s.trim_end_matches('.').to_ascii_lowercase()).filter(|s| is_name(s)) {
            Some(s) => ok(&s),
            None => Err("it must be a name like pbx.example.com, without https:// or a port".into()),
        },
        Address => match said.and_then(|s| s.parse::<IpAddr>().ok()) {
            Some(ip) if !ip.is_unspecified() && !ip.is_multicast() => ok(&ip.to_string()),
            _ => Err("it must be an address like 192.168.1.10".into()),
        },
        Listen => match said.and_then(|s| s.parse::<SocketAddr>().ok()).filter(|a| a.port() > 0) {
            Some(a) => ok(&a.to_string()),
            None => Err("it must be an address and port like 0.0.0.0:8443".into()),
        },
        Country => match said.map(|s| s.trim_start_matches('+')).filter(|s| (1..=3).contains(&s.len()) && is_number(s)) {
            Some(s) => ok(s),
            None => Err("it must be a country code like 44".into()),
        },
        Zone => match word().filter(|s| flow::zone(s).is_some()) {
            Some(s) => ok(s),
            None => Err("there is no such time zone".into()),
        },
        Numbers => {
            let all = v.as_array().filter(|a| a.len() <= 20).ok_or("it must be a list of numbers")?;
            let good = |n: &Value| n.as_str().filter(|n| (2..=8).contains(&n.len()) && is_number(n)).map(Yaml::from);
            all.iter().map(good).collect::<Option<Vec<_>>>().map(Yaml::from).ok_or("each must be 2 to 8 digits".into())
        }
        Mailboxes => {
            let mut to = serde_yaml::Mapping::new();
            for (n, who) in v.as_object().ok_or("it must say who gets the email of each extension")? {
                let who = who.as_str().unwrap_or_default().trim();
                if who.is_empty() {
                    continue;
                }
                if !who.split(',').all(|a| is_email(a.trim())) {
                    return Err(format!("what is given for extension {n} is not an email address"));
                }
                to.insert(n.trim().into(), who.into());
            }
            Ok(Yaml::Mapping(to))
        }
        Folder => {
            let dir = line().ok_or("it must be a folder on this box")?;
            may_write(Path::new(dir))?;
            ok(dir)
        }
        Secret(least, most) => {
            let s = v.as_str().unwrap_or_default();
            // It ends up in phones' settings and in a file, so nothing that could end a line.
            let good = (least..=most).contains(&s.len()) && s.trim() == s && !s.chars().any(char::is_control);
            let good = good && (key != "phone_admin_password" || s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.!@$*+=".contains(c)));
            match good {
                true => Ok(Yaml::Bool(true)),
                false if key == "phone_admin_password" => Err(format!("it must be {least} to {most} letters, digits or -_.!@$*+=")),
                false => Err(format!("it must be {least} to {most} characters, without a space at either end")),
            }
        }
    }
}

fn is_number(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii_digit())
}

fn is_email(s: &str) -> bool {
    let plain = !s.chars().any(|c| c.is_whitespace() || c.is_control() || "<>,;\"".contains(c));
    plain && s.split_once('@').is_some_and(|(a, b)| !a.is_empty() && !b.is_empty() && !b.contains('@'))
}

fn may_write(dir: &Path) -> Result<(), String> {
    if !dir.is_absolute() {
        return Err("it must be a full path, beginning with /".into());
    }
    if !dir.is_dir() {
        return Err(format!("there is no folder {} on this box. If it is on another computer, connect that first", dir.display()));
    }
    let trial = dir.join(format!(".commos-{}", commos_core::common::Uuid::now_v7()));
    let done = std::fs::write(&trial, b"");
    let _ = std::fs::remove_file(&trial);
    done.map_err(|e| {
        format!(
            "CommOS may not write in {} ({e}). Give the user it runs as access and, if it runs as a service, add \
             ReadWritePaths={} to that",
            dir.display(),
            dir.display()
        )
    })
}

/// Whether this is a full name in DNS, not an address.
pub fn is_name(s: &str) -> bool {
    let part = |p: &str| {
        (1..=63).contains(&p.len())
            && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !p.starts_with('-')
            && !p.ends_with('-')
    };
    s.len() <= 253 && s.contains('.') && s.split('.').all(part) && s.rsplit('.').next().is_some_and(|l| l.bytes().any(|b| b.is_ascii_alphabetic()))
}

/// What only makes sense together.
fn check_all(cfg: &Config, before: &Config) -> Result<(), String> {
    if cfg.phone_encryption && cfg.sips_listen.is_none() {
        return Err("phones can only be set up to encrypt if encrypted phone connections are on".into());
    }
    if let Some(s) = &cfg.smtp {
        if s.username.is_some() != s.password.is_some() {
            return Err("the email server needs both a user name and a password, or neither".into());
        }
    }
    let mut taken = BTreeSet::new();
    let https = cfg.https_listen.map(|a| ("HTTPS", a.port()));
    if let Some((what, port)) = ports(cfg).chain(https).find(|(_, p)| !taken.insert(*p)) {
        return Err(format!("port {port} cannot be used for {what}: it is in use for something else here"));
    }
    // One that is not ours yet has to be free.
    for (new, old) in [(cfg.https_listen, before.https_listen), (cfg.sips_listen, before.sips_listen)] {
        let Some(a) = new.filter(|_| new != old) else { continue };
        let ours = ports(before).chain(before.https_listen.map(|a| ("", a.port()))).any(|(_, p)| p == a.port());
        if let (false, Err(e)) = (ours, std::net::TcpListener::bind(a)) {
            return Err(format!("port {} cannot be used on this box: {e}", a.port()));
        }
    }
    Ok(())
}

// --- keeping it ----------------------------------------------------------------------------------

struct Inner {
    file: Yaml,
    data_dir: PathBuf,
    /// What CommOS started with.
    running: Config,
    /// Passwords have been changed since. They are not part of the configuration itself.
    new_secrets: AtomicBool,
    choices: Mutex<Choices>,
    /// Somebody asked for a restart as soon as nobody is on the phone.
    waiting: AtomicBool,
}

#[derive(Clone)]
pub struct Settings(Arc<Inner>);

impl Settings {
    /// Read `pbx.yaml` and what was chosen on top of it. Also what is to be put in the log, which is not
    /// open yet.
    pub fn load(path: &Path) -> Result<(Config, Settings, Vec<String>), ConfigError> {
        let raw = match path.exists() {
            true => std::fs::read_to_string(path)
                .map_err(|source| ConfigError::Io { path: path.display().to_string(), source })?,
            false => String::new(),
        };
        let mut said = Vec::new();
        if raw.is_empty() {
            said.push(format!("{} is empty or missing; starting with the defaults", path.display()));
        }
        Self::over(&raw, &mut said).map(|(cfg, s)| (cfg, s, said))
    }

    pub fn over(raw: &str, said: &mut Vec<String>) -> Result<(Config, Settings), ConfigError> {
        let raw = if raw.trim().is_empty() { "{}" } else { raw };
        // Its mistakes are its author's to mend.
        let base = Config::from_yaml(raw)?;
        let file: Yaml = serde_yaml::from_str(raw).map_err(|e| ConfigError::Parse(e.to_string()))?;
        let data_dir = PathBuf::from(&base.data_dir);
        let mut choices = match read(&data_dir) {
            Ok(c) => c,
            Err(e) => {
                said.push(format!("IGNORING what was chosen in the dashboard: {e}"));
                Choices::new()
            }
        };
        choices.retain(|key, value| {
            let lost = is_secret(key) && !value.is_null() && std::fs::read(secret_file(&data_dir, key)).is_err();
            if lost {
                said.push(format!("the {key} chosen in the dashboard cannot be read; going by pbx.yaml"));
            }
            !lost && kind(key).is_some()
        });
        let running = match assemble(&file, &choices, &data_dir) {
            Ok(c) => c,
            Err(e) => {
                said.push(format!("IGNORING what was chosen in the dashboard: {e}"));
                choices.clear();
                assemble(&file, &choices, &data_dir).map_err(ConfigError::Parse)?
            }
        };
        let mut cfg = running.clone();
        // Nobody asked for this one, so it gives way.
        let asked = at(&file, "https_listen").is_some() || choices.contains_key("https_listen");
        if let (false, Some(Err(e))) = (asked, cfg.https_listen.map(std::net::TcpListener::bind)) {
            said.push(format!("not serving HTTPS on port {}: {e}. Choose another in the dashboard, under Settings", HTTPS.port()));
            cfg.https_listen = None;
        }
        let inner = Inner {
            file,
            data_dir,
            running,
            new_secrets: Default::default(),
            choices: Mutex::new(choices),
            waiting: Default::default(),
        };
        Ok((cfg, Settings(Arc::new(inner))))
    }

    fn chosen(&self) -> Choices {
        self.0.choices.lock().expect("settings").clone()
    }

    fn with(&self, choices: &Choices) -> Result<Config, String> {
        assemble(&self.0.file, choices, &self.0.data_dir)
    }

    /// The configuration as it will be after the next start.
    pub fn next(&self) -> Config {
        self.with(&self.chosen()).unwrap_or_else(|_| self.0.running.clone())
    }

    /// Make choices, and take others back. All of them or, if one is wrong, none.
    pub fn choose(&self, set: &BTreeMap<String, Value>, forget: &[String]) -> Result<(), String> {
        let mut now = self.0.choices.lock().expect("settings");
        let (next, _) = self.checked(&now, set, forget)?;
        self.keep(&mut now, next, set)
    }

    /// What the configuration would be with these choices, if they are all right. Nothing is kept: a
    /// password among them is not there to be read.
    pub fn look_ahead(&self, set: &BTreeMap<String, Value>, forget: &[String]) -> Result<Config, String> {
        self.checked(&self.chosen(), set, forget).map(|(_, cfg)| cfg)
    }

    fn checked(&self, now: &Choices, set: &BTreeMap<String, Value>, forget: &[String]) -> Result<(Choices, Config), String> {
        let mut next = now.clone();
        for key in forget {
            kind(key).ok_or(format!("{key} cannot be set here"))?;
            next.remove(key);
        }
        for (key, value) in set {
            let kind = kind(key).ok_or(format!("{key} cannot be set here"))?;
            next.insert(key.clone(), check(key, kind, value).map_err(|e| format!("{key}: {e}"))?);
        }
        let cfg = self.with(&next).map_err(|e| match e.contains("missing field `from`") {
            true => "smtp.from: say which address the email comes from".to_string(),
            false => e,
        })?;
        check_all(&cfg, &self.0.running)?;
        Ok((next, cfg))
    }

    fn keep(&self, now: &mut Choices, next: Choices, set: &BTreeMap<String, Value>) -> Result<(), String> {
        let io = |e: std::io::Error| format!("it could not be saved: {e}");
        let secrets = || set.iter().filter(|(k, v)| is_secret(k) && !next[*k].is_null() && v.is_string());
        for (key, value) in secrets() {
            write_private(&secret_file(&self.0.data_dir, key), value.as_str().unwrap_or_default().as_bytes()).map_err(io)?;
            self.0.new_secrets.store(true, Ordering::SeqCst);
        }
        write(&self.0.data_dir, &next).map_err(io)?;
        for key in now.keys().filter(|k| is_secret(k) && next.get(*k).is_none_or(Yaml::is_null)) {
            let _ = std::fs::remove_file(secret_file(&self.0.data_dir, key));
        }
        *now = next;
        Ok(())
    }

    /// Whether something was chosen that takes a restart to come into force.
    pub fn is_restart_needed(&self) -> bool {
        self.0.new_secrets.load(Ordering::SeqCst) || json!(self.next()) != json!(self.0.running)
    }

    /// Everything there is to choose: what it will be, what it would be otherwise, and who said so.
    pub fn describe(&self) -> Value {
        let choices = self.chosen();
        let seen = |cfg: Result<Config, String>| json!(cfg.unwrap_or_else(|_| self.0.running.clone()));
        let (next, file) = (json!(self.next()), seen(self.with(&Choices::new())));
        let default = seen(assemble(&Yaml::Null, &Choices::new(), &self.0.data_dir));
        let look = |all: &Value, key: &str| {
            let v = key.split('.').try_fold(all, |v, part| v.get(part)).cloned().unwrap_or(Value::Null);
            // Of a secret, only whether there is one.
            if is_secret(key) { json!(!v.is_null()) } else { v }
        };
        let one = |key: &str| {
            let from = if choices.contains_key(key) {
                "here"
            } else if at(&self.0.file, key).is_some() {
                "file"
            } else {
                "default"
            };
            json!({ "value": look(&next, key), "otherwise": look(&file, key), "default": look(&default, key), "from": from })
        };
        let all: serde_json::Map<String, Value> = KNOWN.iter().map(|(k, _)| (k.to_string(), one(k))).collect();
        json!({
            "settings": all,
            "restart_needed": self.is_restart_needed(),
            "waiting": self.0.waiting.load(Ordering::SeqCst),
        })
    }

    pub fn wait_for_quiet(&self, on: bool) {
        self.0.waiting.store(on, Ordering::SeqCst);
    }

    pub fn is_waiting(&self) -> bool {
        self.0.waiting.load(Ordering::SeqCst)
    }
}

fn read(data_dir: &Path) -> Result<Choices, String> {
    match std::fs::read_to_string(data_dir.join(FILE)) {
        Ok(s) if s.trim().is_empty() => Ok(Choices::new()),
        Ok(s) => serde_yaml::from_str(&s).map_err(|e| format!("{FILE}: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Choices::new()),
        Err(e) => Err(format!("{FILE}: {e}")),
    }
}

fn write(data_dir: &Path, choices: &Choices) -> std::io::Result<()> {
    let head = "# What was chosen in the dashboard, under Settings. It wins over pbx.yaml. CommOS writes this file.\n";
    let body = serde_yaml::to_string(choices).map_err(std::io::Error::other)?;
    write_private(&data_dir.join(FILE), format!("{head}{body}").as_bytes())
}

/// After a backup was put in place: keep this box's own addresses and folders, which `before` has, and
/// not those of the box the backup is of.
pub fn keep_own(data_dir: &Path, before: &Path) -> std::io::Result<()> {
    let (Ok(mut now), Ok(old)) = (read(data_dir), read(before)) else { return Ok(()) };
    let had = now.clone();
    for key in OF_THIS_BOX {
        now.remove(*key);
        now.extend(old.get_key_value(*key).map(|(k, v)| (k.clone(), v.clone())));
    }
    // It needs encrypted connections, which may just have gone.
    if now.get("sips_listen").is_none_or(Yaml::is_null) {
        now.remove("phone_encryption");
    }
    if now == had { Ok(()) } else { write(data_dir, &now) }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("commos-settings-{}", commos_core::common::Uuid::now_v7()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn open(d: &Path, yaml: &str) -> (Config, Settings, Vec<String>) {
        let mut said = Vec::new();
        let raw = format!("data_dir: \"{}\"\nhttps_listen: null\n{yaml}", d.display());
        let (c, s) = Settings::over(&raw, &mut said).unwrap();
        (c, s, said)
    }

    fn set(s: &Settings, what: Value) -> Result<(), String> {
        s.choose(&serde_json::from_value(what).unwrap(), &[])
    }

    #[test]
    fn choices_win_until_taken_back() {
        let d = dir();
        let yaml = "no_answer_rings: 4\ntimezone: UTC\nmedia_ip: 10.0.0.1\n";
        let (c, s, _) = open(&d, yaml);
        assert_eq!((c.no_answer_rings, s.is_restart_needed()), (4, false));
        set(&s, json!({"no_answer_rings": 7, "recordings_keep_days": 90})).unwrap();
        assert!(s.is_restart_needed());

        let (c, s, said) = open(&d, yaml);
        assert_eq!((c.no_answer_rings, c.recordings_keep_days, s.is_restart_needed()), (7, Some(90), false));
        assert!(said.is_empty());
        let all = s.describe();
        assert_eq!(all["settings"]["no_answer_rings"], json!({"value": 7, "otherwise": 4, "default": 5, "from": "here"}));
        assert_eq!(all["settings"]["media_ip"]["from"], "file");
        set(&s, json!({"server_name": "PBX.Example.com."})).unwrap();
        assert_eq!(open(&d, yaml).0.server_name.as_deref(), Some("pbx.example.com"));
        // None is a choice as well, and not the same as leaving it to the file.
        set(&s, json!({"timezone": null})).unwrap();
        s.choose(&Default::default(), &["no_answer_rings".into()]).unwrap();
        let (c, ..) = open(&d, yaml);
        assert_eq!((c.no_answer_rings, c.timezone), (4, None));
    }

    #[test]
    fn one_wrong_and_nothing_changes() {
        let d = dir();
        let (_, s, _) = open(&d, "");
        for wrong in [
            json!({"voicemail_enabled": false, "no_answer_rings": 0}),
            json!({"on_decline": "shout"}),
            json!({"data_dir": "/"}),
            json!({"ntp_server": "a\nstatic.security.user_password = x"}),
            json!({"phone_admin_password": "abc def"}),
            json!({"phone_admin_password": "abcdef\n"}),
            json!({"admin_password": null}),
            json!({"admin_password": "short"}),
            json!({"timezone": "Mars/Base"}),
            json!({"recordings_dir": "/not/there"}),
            json!({"recordings_dir": "here"}),
            json!({"media_ip": "0.0.0.0"}),
            json!({"phone_encryption": true}),
            json!({"server_name": "192.168.1.10"}),
            json!({"server_name": "https://pbx.example.com"}),
            json!({"server_name": "pbx.example.com:8443"}),
            json!({"server_name": "pbx"}),
            json!({"https_listen": "0.0.0.0:8080"}),
            json!({"smtp.host": "mail.example.com"}),
            json!({"smtp.host": "mail.example.com", "smtp.from": "a@b.example", "smtp.username": "me"}),
            json!({"smtp.mailboxes": {"200": "not an address"}}),
            json!({"emergency_numbers": ["11x"]}),
        ] {
            assert!(set(&s, wrong.clone()).is_err(), "{wrong}");
        }
        assert!(!d.join(FILE).exists() && !s.is_restart_needed());
    }

    #[test]
    fn passwords_are_kept_apart_and_never_told() {
        let d = dir();
        let (_, s, _) = open(&d, "");
        let mail = json!({"smtp.host": "mail.example.com", "smtp.port": 587, "smtp.from": "pbx@b.example",
            "smtp.username": "me", "smtp.password": "hush hush", "smtp.mailboxes": {"200": "a@b.example"}});
        set(&s, mail).unwrap();
        assert!(!std::fs::read_to_string(d.join(FILE)).unwrap().contains("hush"));
        assert!(!s.describe().to_string().contains("hush"));
        assert_eq!(s.describe()["settings"]["smtp.password"]["value"], true);
        let smtp = open(&d, "").0.smtp.unwrap();
        assert_eq!(smtp.password.unwrap().resolve().unwrap(), "hush hush");
        // The same password again is as good as a new one.
        let (_, s, _) = open(&d, "");
        set(&s, json!({"smtp.password": "hush"})).unwrap();
        assert!(s.is_restart_needed());
        // Without a server, no email.
        set(&s, json!({"smtp.host": null})).unwrap();
        assert!(open(&d, "").0.smtp.is_none());
        set(&s, json!({"smtp.username": null, "smtp.password": null})).unwrap();
        assert!(!secret_file(&d, "smtp.password").exists());
    }

    #[test]
    fn a_broken_file_never_keeps_it_from_starting() {
        let d = dir();
        for bad in [": : :", "no_answer_rings: lots", "[1, 2]", "smtp.host: x"] {
            std::fs::write(d.join(FILE), bad).unwrap();
            let (c, _, said) = open(&d, "no_answer_rings: 3");
            assert_eq!((c.no_answer_rings, said.len()), (3, 1), "{bad}");
        }
        std::fs::write(d.join(FILE), "admin_password: true\nno_answer_rings: 6").unwrap();
        let (c, _, said) = open(&d, "");
        assert!(c.admin_password.is_none() && c.no_answer_rings == 6 && said.len() == 1);
        std::fs::write(d.join(FILE), "something_we_no_longer_have: 1\nno_answer_rings: 6").unwrap();
        assert_eq!(open(&d, "").0.no_answer_rings, 6);
    }

    #[test]
    fn a_backup_brings_no_addresses_of_another_box() {
        let (d, old) = (dir(), dir());
        std::fs::write(d.join(FILE), "media_ip: 10.9.9.9\nno_answer_rings: 6\nbackup.dir: /mnt/other").unwrap();
        std::fs::write(old.join(FILE), "media_ip: 10.0.0.1\nno_answer_rings: 3").unwrap();
        keep_own(&d, &old).unwrap();
        let now = read(&d).unwrap();
        assert_eq!(now.len(), 2);
        assert_eq!((now["media_ip"].as_str(), now["no_answer_rings"].as_u64()), (Some("10.0.0.1"), Some(6)));
    }

    #[test]
    fn what_nobody_said_comes_from_this_computer() {
        let c = Settings::over("", &mut Vec::new()).unwrap().1.next();
        assert_eq!(c.https_listen.is_some(), cfg!(feature = "tls"));
        assert_eq!(Some(c.media_ip), onboarding::primary_host_ip().or(Some(c.media_ip)));
        // Said to be off, it stays off. And it keeps out of the way of others.
        for yaml in ["https_listen: null", "listen: 0.0.0.0:8443"] {
            assert!(Settings::over(yaml, &mut Vec::new()).unwrap().0.https_listen.is_none(), "{yaml}");
        }
    }
}
