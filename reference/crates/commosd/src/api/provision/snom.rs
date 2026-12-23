//! Snom phones: the XML form of <https://service.snom.com>, "Auto Provisioning".
//!
//! A phone that is given only a folder asks for `snomD345.htm`, which would be for all phones of that model and
//! may hold no account, and then for its own, `snomD345-000413A11FA7.htm`. We have only the second.
//!
//! `perm=""` lets people change a setting on the phone until it next starts.

use super::{zones, Phone, VOICEMAIL_ACCESS_CODE};

/// The last function key each model has, not counting expansion modules. The first, 0, is the phone's own line.
const LAST_KEY: &[(&str, usize)] = &[
    ("120", 1), ("140", 1), ("150", 1),
    ("315", 4), ("345", 47), ("375", 11), ("385", 47),
    ("713", 3), ("715", 4), ("717", 2), ("725", 17), ("735", 31), ("745", 31), ("765", 15), ("785", 23),
    ("862", 31), ("865", 39),
];

/// The model, such as `D345`, from the name of the file it asks for, or from what it says of itself.
fn model(of: &str) -> Option<String> {
    let of = of.to_ascii_lowercase();
    let rest = &of[of.find("snom")? + 4..];
    let model: String = rest.chars().take_while(char::is_ascii_alphanumeric).collect();
    model.ends_with(|c: char| c.is_ascii_digit()).then(|| model.to_ascii_uppercase())
}

/// The number of the last key of a model. Some older ones have no D in their name.
fn last_key(model: &str) -> Option<usize> {
    let digits = model.trim_start_matches('D');
    LAST_KEY.iter().find(|(m, _)| *m == digits).map(|(_, last)| *last)
}

/// What stands between tags or, in quotes, inside one. Characters that XML does not have are left out.
fn escape(s: &str) -> String {
    let s: String = s.chars().filter(|c| !c.is_control()).collect();
    super::xml_escape(&s).replace('"', "&quot;")
}

pub(super) fn render(p: &Phone) -> String {
    let model = [Some(p.file), p.user_agent].into_iter().flatten().find_map(model).unwrap_or_default();
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<settings>\n<phone-settings>\n");
    let mut write = |name: &str, value: &str| {
        // The settings of an account say of which.
        let which = if name.starts_with("user_") { " idx=\"1\"" } else { "" };
        out.push_str(&format!("<{name}{which} perm=\"\">{}</{name}>\n", escape(value)));
    };
    // The operator's own, from `provision/snom.cfg`, stand in for ours.
    for (name, value) in p.overlay {
        write(name, value);
    }
    let mut set = |name: &str, value: &str| {
        if !p.overlay.iter().any(|(n, _)| n == name) {
            write(name, value);
        }
    };
    set("user_active", "on");
    set("user_realname", p.name);
    // On its screen only.
    set("user_idle_text", p.shown);
    set("user_name", p.number);
    set("user_pname", p.number);
    set("user_pass", p.secret);
    let plain = match p.connect.port {
        5060 => p.connect.proxy.clone(),
        port => format!("{}:{port}", p.connect.proxy),
    };
    let encrypted = p.connect.tls_port;
    // Where lamps are asked for too.
    let host = match (&p.connect.domain, encrypted) {
        (Some(d), _) => d.clone(),
        (None, Some(_)) => p.connect.proxy.clone(),
        (None, None) => plain,
    };
    set("user_host", &host);
    // Always said, so that a phone forgets what it was told before.
    let outbound = match (encrypted, &p.connect.domain) {
        (Some(port), _) => format!("{}:{port};transport=tls", p.connect.proxy),
        (None, Some(_)) => format!("{}:{};transport=udp", p.connect.proxy, p.connect.port),
        (None, None) => String::new(),
    };
    set("user_outbound", &outbound);
    let secure = encrypted.is_some();
    set("user_srtp", if secure { "on" } else { "off" });
    set("user_savp", if secure { "mandatory" } else { "off" });
    // The key exchange we have is AES_CM_128_HMAC_SHA1_80.
    set("user_auth_tag", "off");
    set("user_expiry", "3600");
    set("user_mailbox", p.number);
    // The Message key calls this (firmware 10.1.45 and later).
    set("user_mailbox_retrieve", VOICEMAIL_ACCESS_CODE);
    set("ntp_server", p.ntp);
    if let Some(zone) = p.zone {
        match zones::snom(zone) {
            Some(code) => set("timezone", code),
            None => tracing::warn!(zone, mac = p.mac, "provisioning: Snom phones have no code for this time zone that is known to be right; set it on the phone"),
        }
    }
    if let Some(password) = p.admin_password {
        // The D8xx have other names for the web page's.
        let (user, pass) = match model.starts_with("D8") {
            true => ("webserver_admin_name", "webserver_admin_password"),
            false => ("http_user", "http_pass"),
        };
        set(user, "admin");
        set(pass, password);
        set("admin_mode_password", password);
        set("admin_mode_password_confirm", password);
        set("admin_mode", "off");
    }
    out.push_str("</phone-settings>\n");

    match last_key(&model) {
        _ if p.keys.is_empty() => {}
        None => tracing::warn!(mac = p.mac, model, "provisioning: no keys are set up, as we do not know how many this model has"),
        Some(last) => {
            out.push_str("<functionKeys e=\"2\">\n");
            for (i, (number, label)) in (1..=last).zip(p.keys) {
                let (label, number, host) = (escape(label), escape(number), escape(&host));
                out.push_str(&format!("<fkey idx=\"{i}\" context=\"active\" label=\"{label}\" perm=\"\">blf sip:{number}@{host};user=phone</fkey>\n"));
            }
            out.push_str("</functionKeys>\n");
        }
    }

    // Added to what is in the phone: entries are recognised by their number, and people's own stay.
    let others: Vec<_> = p.names.iter().filter(|(number, _)| number != p.number).take(2000).collect();
    if !others.is_empty() {
        out.push_str("<tbook e=\"2\">\n");
        for (number, name) in others {
            let (number, name) = (escape(number), escape(name));
            out.push_str(&format!("<item context=\"active\" type=\"\"><name>{name}</name><number>{number}</number><number_type>sip</number_type></item>\n"));
        }
        out.push_str("</tbook>\n");
    }

    if let Some(pem) = p.authority.filter(|_| secure) {
        let body: String = pem.lines().filter(|l| !l.starts_with("-----")).map(|l| format!("{l}\n")).collect();
        out.push_str(&format!("<certificates>\n<certificate type=\"base64\">\n{body}</certificate>\n</certificates>\n"));
    }
    out.push_str("</settings>\n");
    out
}
