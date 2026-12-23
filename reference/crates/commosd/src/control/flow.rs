//! Call flows as they are executed: the `graph` of a [`CallFlow`] turned into steps.
//!
//! A graph has `nodes`, each with an `id` and a `type`, joined by `edges` (`from`, `to` and, where a
//! node has several ways out, `on`). A call starts at the node named by `entry`, or the first.
//!
//! | `type` | does | ways out (`on`) |
//! |---|---|---|
//! | `HOURS` | is it within the `weekly` hours, and not one of the `holidays`? | `open`, `closed` |
//! | `CALLER` | is the caller one of `numbers`? | `yes`, `no` |
//! | `PLAY` | plays the recording `object_id` | (any) |
//! | `GOTO` | sends the call to `destination_ref` | none |
//!
//! `HOURS` takes a `timezone` (the system's if not given) and an `override` of `OPEN` or `CLOSED`, for
//! the day something unexpected happens.
//!
//! [`CallFlow`]: commos_core::entities::call_flow::CallFlow

use std::collections::{HashMap, HashSet};

use commos_core::common::Uuid;
use jiff::civil::{Date, Time, Weekday};
use jiff::tz::TimeZone;
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct Flow {
    pub entry: String,
    pub nodes: HashMap<String, Node>,
}

#[derive(Debug, Clone)]
pub enum Node {
    Hours { hours: Box<Hours>, open: String, closed: String },
    Caller { numbers: Vec<String>, yes: String, no: String },
    Play { object_id: Uuid, next: String },
    Goto(String),
}

#[derive(Debug, Clone, Default)]
pub struct Hours {
    zone: Option<TimeZone>,
    /// Day of the week, from and to; a `to` that is not later than `from` is on the next day.
    weekly: Vec<(Weekday, Time, Time)>,
    holidays: Vec<Holiday>,
    forced: Option<bool>,
}

#[derive(Debug, Clone, Copy)]
enum Holiday {
    On(Date),
    /// Month and day, every year.
    Yearly(i8, i8),
}

#[derive(Deserialize)]
struct RawNode {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(flatten)]
    rest: serde_json::Map<String, Value>,
}
#[derive(Deserialize)]
struct RawEdge {
    from: String,
    to: String,
    on: Option<String>,
}

impl Flow {
    /// Read a graph, or say everything that is wrong with it.
    pub fn parse(graph: &Value) -> Result<Flow, Vec<String>> {
        let part = |k: &str| graph.get(k).cloned().unwrap_or_else(|| Value::Array(vec![]));
        let raw: Vec<RawNode> = serde_json::from_value(part("nodes")).map_err(|e| vec![format!("nodes: {e}")])?;
        let edges: Vec<RawEdge> = serde_json::from_value(part("edges")).map_err(|e| vec![format!("edges: {e}")])?;
        let mut problems = Vec::new();
        let ids: HashSet<&str> = raw.iter().map(|n| n.id.as_str()).collect();
        if ids.len() != raw.len() {
            problems.push("two nodes have the same id".into());
        }
        for e in &edges {
            for end in [&e.from, &e.to] {
                if !ids.contains(end.as_str()) {
                    problems.push(format!("an edge leads to or from {end}, which does not exist"));
                }
            }
        }
        let entry = graph.get("entry").and_then(Value::as_str).or(raw.first().map(|n| n.id.as_str()));
        let Some(entry) = entry.filter(|e| ids.contains(e)).map(str::to_string) else {
            problems.push("there is nowhere to start".into());
            return Err(problems);
        };
        let mut nodes = HashMap::new();
        for n in &raw {
            let way = |on: &str| {
                edges
                    .iter()
                    .find(|e| e.from == n.id && e.on.as_deref().is_none_or(|o| o.eq_ignore_ascii_case(on)))
                    .map(|e| e.to.clone())
                    .ok_or_else(|| format!("{}: nothing follows when {on}", n.id))
            };
            let text = |k: &str| n.rest.get(k).and_then(Value::as_str).filter(|s| !s.trim().is_empty());
            let node = (|| {
                Ok(match n.kind.to_ascii_uppercase().as_str() {
                    "HOURS" => Node::Hours {
                        hours: Box::new(Hours::parse(&n.rest).map_err(|e| format!("{}: {e}", n.id))?),
                        open: way("open")?,
                        closed: way("closed")?,
                    },
                    "CALLER" => Node::Caller {
                        numbers: words(n.rest.get("numbers")),
                        yes: way("yes")?,
                        no: way("no")?,
                    },
                    "PLAY" => Node::Play {
                        object_id: text("object_id")
                            .and_then(|s| Uuid::parse(s).ok())
                            .ok_or(format!("{}: object_id is missing", n.id))?,
                        next: way("done")?,
                    },
                    "GOTO" => Node::Goto(
                        text("destination_ref").ok_or(format!("{}: destination_ref is missing", n.id))?.to_string(),
                    ),
                    other => return Err(format!("{}: there is no {other} node", n.id)),
                })
            })();
            match node {
                Ok(node) => drop(nodes.insert(n.id.clone(), node)),
                Err(e) => problems.push(e),
            }
        }
        // Everything should be reachable, or something was forgotten.
        let mut seen = HashSet::from([entry.as_str()]);
        let mut next = vec![entry.as_str()];
        while let Some(at) = next.pop() {
            for e in edges.iter().filter(|e| e.from == at) {
                if seen.insert(&e.to) {
                    next.push(&e.to);
                }
            }
        }
        problems.extend(raw.iter().filter(|n| !seen.contains(n.id.as_str())).map(|n| format!("nothing leads to {}", n.id)));
        if problems.is_empty() { Ok(Flow { entry, nodes }) } else { Err(problems) }
    }
}

fn words(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).into_iter().flatten().filter_map(|x| Some(x.as_str()?.to_string())).collect()
}

/// A time zone by IANA name (`Europe/Oslo`) or POSIX rule (`CET-1CEST,M3.5.0,M10.5.0/3`).
pub fn zone(name: &str) -> Option<TimeZone> {
    TimeZone::get(name.trim()).ok().or_else(|| TimeZone::posix(name.trim()).ok())
}

/// The time zone to use where none is given: the configured one, or the system's.
pub fn default_zone(name: Option<&str>) -> TimeZone {
    match name.map(|n| (n, zone(n))) {
        Some((_, Some(z))) => z,
        Some((n, None)) => {
            tracing::warn!(timezone = n, "unknown time zone; opening hours use the system's");
            TimeZone::system()
        }
        None => TimeZone::system(),
    }
}

impl Hours {
    fn parse(n: &serde_json::Map<String, Value>) -> Result<Hours, String> {
        let mut h = Hours::default();
        if let Some(z) = n.get("timezone").and_then(Value::as_str) {
            h.zone = Some(zone(z).ok_or(format!("there is no time zone {z}"))?);
        }
        h.forced = match n.get("override").and_then(Value::as_str) {
            Some("OPEN") => Some(true),
            Some("CLOSED") => Some(false),
            _ => None,
        };
        for w in n.get("weekly").and_then(Value::as_array).into_iter().flatten() {
            let at = |k: &str| {
                let s = w.get(k).and_then(Value::as_str).unwrap_or_default();
                // People write 24:00 for the end of the day.
                let s = if s == "24:00" { "00:00" } else { s };
                Time::strptime("%H:%M", s).map_err(|_| format!("{k} is not a time like 09:00"))
            };
            let (from, to) = (at("from")?, at("to")?);
            for d in words(w.get("days")) {
                let day = match d.to_ascii_uppercase().get(..3) {
                    Some("MON") => Weekday::Monday,
                    Some("TUE") => Weekday::Tuesday,
                    Some("WED") => Weekday::Wednesday,
                    Some("THU") => Weekday::Thursday,
                    Some("FRI") => Weekday::Friday,
                    Some("SAT") => Weekday::Saturday,
                    Some("SUN") => Weekday::Sunday,
                    _ => return Err(format!("{d} is not a day")),
                };
                h.weekly.push((day, from, to));
            }
        }
        for x in n.get("holidays").and_then(Value::as_array).into_iter().flatten() {
            let s = x.get("date").and_then(Value::as_str).or(x.as_str()).unwrap_or_default();
            // Without a year it is every year. 2024 has a 29 February.
            h.holidays.push(match (s.parse::<Date>(), format!("2024-{s}").parse::<Date>()) {
                (Ok(d), _) => Holiday::On(d),
                (_, Ok(d)) => Holiday::Yearly(d.month(), d.day()),
                _ => return Err(format!("{s} is not a date like 2026-12-25 or 12-25")),
            });
        }
        Ok(h)
    }

    pub fn is_open(&self, now: Timestamp, default_zone: &TimeZone) -> bool {
        if let Some(open) = self.forced {
            return open;
        }
        let local = now.to_zoned(self.zone.clone().unwrap_or_else(|| default_zone.clone())).datetime();
        let (today, time) = (local.date(), local.time());
        let holiday = |d: Date| {
            self.holidays.iter().any(|h| match *h {
                Holiday::On(x) => x == d,
                Holiday::Yearly(m, day) => (m, day) == (d.month(), d.day()),
            })
        };
        let yesterday = today.yesterday().unwrap_or(today);
        self.weekly.iter().any(|&(day, from, to)| {
            let overnight = to <= from;
            (day == today.weekday() && !holiday(today) && time >= from && (overnight || time < to))
                || (overnight && day == yesterday.weekday() && !holiday(yesterday) && time < to)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn opening_hours() {
        let node = json!({
            "timezone": "Europe/Oslo",
            "weekly": [
                {"days": ["MON", "TUE", "WED", "THU", "FRI"], "from": "09:00", "to": "17:00"},
                {"days": ["SAT"], "from": "20:00", "to": "02:00"}
            ],
            "holidays": [{"date": "2026-05-14", "name": "Ascension"}, {"date": "12-25"}]
        });
        let h = Hours::parse(node.as_object().unwrap()).unwrap();
        let open = |t: &str| h.is_open(t.parse().unwrap(), &TimeZone::UTC);
        assert!(open("2026-07-06T07:00:00Z"), "Monday 09:00, summer time");
        assert!(!open("2026-07-06T15:00:00Z"), "17:00 is closed");
        assert!(!open("2026-01-05T07:30:00Z") && open("2026-01-05T08:00:00Z"), "winter time");
        assert!(open("2026-07-11T23:30:00Z"), "01:30 on Sunday belongs to Saturday");
        assert!(!open("2026-07-12T00:00:00Z"));
        assert!(!open("2026-05-14T10:00:00Z") && !open("2026-12-25T10:00:00Z") && !open("2028-12-25T10:00:00Z"));
        for bad in [json!({"timezone": "Mars"}), json!({"weekly": [{"days": ["XXX"], "from": "1:00", "to": "2:00"}]}),
            json!({"weekly": [{"days": ["MON"], "from": "9", "to": "2:00"}]}), json!({"holidays": ["soon"]})]
        {
            assert!(Hours::parse(bad.as_object().unwrap()).is_err(), "{bad}");
        }
        assert!(zone("CET-1CEST,M3.5.0,M10.5.0/3").is_some());
    }

    #[test]
    fn a_graph_must_make_sense() {
        let good = json!({
            "nodes": [{"id": "h", "type": "HOURS"}, {"id": "a", "type": "GOTO", "destination_ref": "sip:200"},
                      {"id": "b", "type": "GOTO", "destination_ref": "voicemail:200"}],
            "edges": [{"from": "h", "to": "a", "on": "open"}, {"from": "h", "to": "b", "on": "closed"}]
        });
        assert_eq!(Flow::parse(&good).unwrap().entry, "h");
        let bad = json!({
            "nodes": [{"id": "h", "type": "HOURS"}, {"id": "a", "type": "GOTO"}, {"id": "b", "type": "DANCE"}],
            "edges": [{"from": "h", "to": "a", "on": "open"}, {"from": "h", "to": "x", "on": "open"}]
        });
        let problems = Flow::parse(&bad).unwrap_err();
        assert_eq!(problems.len(), 5, "{problems:?}");
        assert!(Flow::parse(&json!({})).is_err());
    }
}
