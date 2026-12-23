//! Who may call whom: the [`Policy`] entities an administrator writes, on top of the platform-wide
//! guardrails in [`super::policy`].
//!
//! The rule with the highest priority that applies decides; among equals, a refusal wins. If none
//! applies the guardrails do. Emergency calls never get as far as this.

use commos_core::entities::document::{Policy, PolicyEffect};

use super::dialplan::normalize_e164;
use super::policy::{classify, DestinationClass};

/// Who a call is judged by.
#[derive(Clone, Copy, Debug)]
pub enum Subject<'a> {
    /// One of our extensions; empty if nobody's in particular.
    Extension(&'a str),
    /// Somebody outside, calling in.
    Caller(&'a str),
}

/// Put rules in the order they are to be tried.
pub fn sort(rules: &mut [Policy]) {
    rules.sort_by_key(|r| (std::cmp::Reverse(r.priority.unwrap_or(0)), r.effect == PolicyEffect::Allow));
}

/// What a rule says about a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Say {
    Yes,
    No,
    /// Yes, once they have said who they are.
    AskWho,
}

/// What `rules` (sorted) say of `who` calling `number`, or `None` if they have nothing to say.
pub fn verdict(rules: &[Policy], who: Subject, number: &str, home: &str) -> Option<Say> {
    let class = classify(number, home);
    rules
        .iter()
        .find(|r| {
            let subject = r.subject.trim();
            let (kind, name) = subject.split_once(':').unwrap_or((subject, ""));
            let about = match (kind, who) {
                ("*", Subject::Extension(_)) => true,
                ("route", Subject::Extension(_)) => named(name) == Some(class),
                ("extension", Subject::Extension(n)) => !n.is_empty() && matches(name, n, home),
                ("caller", Subject::Caller(n)) => matches(name, n, home),
                _ => false,
            };
            about && conditions_met(r, number, class, home)
        })
        .map(|r| match r.effect {
            PolicyEffect::Allow => Say::Yes,
            PolicyEffect::RequireIdentity => Say::AskWho,
            // Nobody is there to approve it.
            PolicyEffect::Deny | PolicyEffect::RequireApproval => Say::No,
        })
}

fn conditions_met(r: &Policy, number: &str, class: DestinationClass, home: &str) -> bool {
    let list = |name: &str| r.conditions.as_ref()?.get(name)?.as_array();
    let words = |l: &Vec<serde_json::Value>, f: &dyn Fn(&str) -> bool| l.iter().filter_map(|v| v.as_str()).any(f);
    list("destinations").is_none_or(|l| words(l, &|c| named(c) == Some(class)))
        && list("numbers").is_none_or(|l| words(l, &|p| matches(p, number, home)))
}

fn named(class: &str) -> Option<DestinationClass> {
    match class.to_ascii_uppercase().as_str() {
        "INTERNAL" => Some(DestinationClass::Internal),
        "NATIONAL" => Some(DestinationClass::National),
        "INTERNATIONAL" => Some(DestinationClass::International),
        _ => None,
    }
}

/// Whether `number` fits `pattern`: a number, with `*` at the end for any continuation. However
/// each is written, they are compared in full international form too.
pub fn matches(pattern: &str, number: &str, home: &str) -> bool {
    let tidy = |s: &str| s.chars().filter(|c| !matches!(c, ' ' | '-' | '(' | ')' | '.')).collect::<String>();
    let (pattern, number) = (tidy(pattern), tidy(number));
    let full = normalize_e164(&number, home);
    match pattern.strip_suffix('*') {
        Some(start) => number.starts_with(start) || full.is_some_and(|f| f.starts_with(start)),
        None => number == pattern || (full.is_some() && full == normalize_e164(&pattern, home)),
    }
}

/// What is wrong with a rule as written, if anything.
pub fn problem(r: &Policy) -> Option<String> {
    let (kind, name) = r.subject.split_once(':').unwrap_or((&r.subject, ""));
    match kind {
        "*" if name.is_empty() => {}
        "extension" | "caller" if !name.trim().is_empty() => {}
        "route" if named(name).is_some() => {}
        _ => return Some("subject must be *, extension:<number>, caller:<number> or route:<internal|national|international>".into()),
    }
    let c = r.conditions.as_ref()?;
    for (k, v) in c {
        let words: Option<Vec<&str>> = v.as_array().and_then(|l| l.iter().map(|x| x.as_str()).collect());
        match (k.as_str(), words) {
            ("numbers", Some(_)) => {}
            ("destinations", Some(l)) if l.iter().all(|c| named(c).is_some()) => {}
            ("numbers" | "destinations", _) => return Some(format!("conditions.{k} is not a list of the right things")),
            _ => return Some(format!("there is no condition called {k}")),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use commos_core::common::{EntityBase, Uuid};

    fn rule(subject: &str, effect: PolicyEffect, conditions: serde_json::Value, priority: i64) -> Policy {
        Policy {
            base: EntityBase::new(Uuid::now_v7()),
            subject: subject.into(),
            effect,
            conditions: conditions.as_object().cloned(),
            priority: Some(priority),
        }
    }

    #[test]
    fn the_most_important_rule_that_applies_decides() {
        use serde_json::json;
        use PolicyEffect::*;
        let mut rules = vec![
            rule("*", Deny, json!({"numbers": ["+1900*"]}), 50),
            rule("extension:1*", Deny, json!({"destinations": ["NATIONAL", "INTERNATIONAL"]}), 10),
            rule("extension:1*", Deny, json!({"numbers": ["1*"]}), 10),
            rule("extension:200", Allow, json!({"destinations": ["INTERNATIONAL"]}), 10),
            rule("extension:201", RequireApproval, json!(null), 0),
            rule("caller:(415) 555-0199", Deny, json!(null), 0),
        ];
        sort(&mut rules);
        let v = |n: &'static str, to| verdict(&rules, Subject::Extension(n), to, "1");
        assert_eq!(v("101", "4155550100"), Some(Say::No), "a room cannot call out");
        assert_eq!(v("101", "102"), Some(Say::No), "nor another room");
        assert_eq!(v("101", "200"), None, "but reception is fine");
        assert_eq!(v("200", "011442079460000"), Some(Say::Yes));
        assert_eq!(v("200", "9005550100"), Some(Say::No), "premium numbers are blocked for all");
        assert_eq!(v("201", "300"), Some(Say::No));
        assert_eq!(verdict(&rules, Subject::Caller("+14155550199"), "200", "1"), Some(Say::No));
        assert_eq!(verdict(&rules, Subject::Caller("+14155550198"), "200", "1"), None);
        assert!(rules.iter().all(|r| problem(r).is_none()));
        assert!(problem(&rule("ext:1", Deny, json!(null), 0)).is_some());
        assert!(problem(&rule("*", Deny, json!({"number": ["1"]}), 0)).is_some());
    }
}
