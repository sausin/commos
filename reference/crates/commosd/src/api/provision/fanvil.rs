//! Fanvil phones: the text form of Fanvil's "Auto Provision Directions", with the names of settings from its
//! guides for the X series. The phone asks for `001565113af8.cfg`, its MAC address in small letters.
//!
//! A file has a first line of 64 characters, then modules with `name :value` lines, and a last line. What is not
//! in it stays as it is on the phone.
//!
//! Not set, because Fanvil has published nothing that says how: keys that watch others (they can be set on the
//! phone, as a "Memory Key" of the kind "BLF") and encryption (two of its guides give TLS different numbers).

use super::{zones, Phone, VOICEMAIL_ACCESS_CODE};

#[derive(Default)]
struct Config(String);

impl Config {
    fn module(&mut self, name: &str) {
        self.0.push_str(&format!("<{name} CONFIG MODULE>\r\n"));
    }

    fn set(&mut self, name: &str, value: &str) {
        // One line each: nothing in a value may begin another.
        let value: String = value.chars().filter(|c| !c.is_control()).collect();
        self.0.push_str(&format!("{name:<19}:{value}\r\n"));
    }
}

pub(super) fn render(p: &Phone) -> String {
    let mut c = Config(format!("{:<62}\r\n", "<<VOIP CONFIG FILE>>Version:2.0002"));

    c.module("GLOBAL");
    c.set("SNTP Server", p.ntp);
    c.set("Enable SNTP", "1");
    if let Some(zone) = p.zone {
        match zones::fanvil(zone) {
            Some((quarters, place)) => {
                c.set("Time Zone", &quarters.to_string());
                c.set("Location", &place.to_string());
            }
            None => tracing::warn!(zone, mac = p.mac, "provisioning: Fanvil phones have no code for this time zone that is known to be right; set it on the phone"),
        }
    }

    c.module("SIP");
    c.set("SIP1 Phone Number", p.number);
    c.set("SIP1 Display Name", p.name);
    c.set("SIP1 Sip Name", p.connect.domain.as_deref().unwrap_or(&p.connect.proxy));
    c.set("SIP1 Register Addr", p.connect.domain.as_deref().unwrap_or(&p.connect.proxy));
    c.set("SIP1 Register Port", &p.connect.port.to_string());
    c.set("SIP1 Register User", p.number);
    c.set("SIP1 Register Pswd", p.secret);
    c.set("SIP1 Register TTL", "3600");
    c.set("SIP1 Enable Reg", "1");
    if p.connect.domain.is_some() {
        c.set("SIP1 Proxy Addr", &p.connect.proxy);
        c.set("SIP1 Proxy Port", &p.connect.port.to_string());
    }
    c.set("SIP1 Transport", "0");
    c.set("SIP1 MWI Num", VOICEMAIL_ACCESS_CODE);

    if let Some(password) = p.admin_password {
        c.module("MMI");
        c.set("Account1 Name", "admin");
        c.set("Account1 Password", password);
        c.set("Account1 Level", "10");
        // The phone comes with a second one, guest with the password guest.
        c.set("Account2 Name", "guest");
        c.set("Account2 Password", password);
        c.set("Account2 Level", "5");
    }

    c.module("PHONE");
    c.set("LCD Title", p.shown);
    if let Some(base) = p.base {
        c.set("XML-PBook1 Name", "Directory");
        c.set("XML-PBook1 Addr", &format!("http://{base}/yealink-phonebook.xml"));
    }

    // The operator's own modules, from `provision/fanvil.cfg`, as they are.
    for line in p.raw_overlay.lines().map(str::trim_end).filter(|l| !l.is_empty() && !l.starts_with("<<")) {
        c.0.push_str(&format!("{line}\r\n"));
    }
    c.0.push_str("<<END OF FILE>>\r\n");

    if !p.keys.is_empty() || p.connect.tls_port.is_some() {
        tracing::warn!(mac = p.mac, keys = p.keys.len(), encryption = p.connect.tls_port.is_some(),
            "provisioning: on Fanvil phones, keys that show who is busy and encryption have to be set on the phone");
    }
    c.0
}
