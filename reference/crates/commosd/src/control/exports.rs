//! Call records as a spreadsheet.

use std::collections::HashMap;
use std::fmt::Write;

use commos_core::common::{Timestamp, Uuid};
use commos_core::entities::cdr::Cdr;

use crate::store::{Store, StoreError};

const PAGE: usize = 200;

/// A field of a CSV file (RFC 4180). A spreadsheet would run one that begins like a formula, and
/// callers choose what we are told their number is.
fn field(s: &str) -> String {
    let number = s.strip_prefix('+').is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()));
    let s = match s.chars().next() {
        Some('=' | '+' | '-' | '@' | '\t' | '\r') if !number => format!("'{s}"),
        _ => s.to_string(),
    };
    match s.contains([',', '"', '\n', '\r']) {
        true => format!("\"{}\"", s.replace('"', "\"\"")),
        false => s,
    }
}

fn number(uri: &str) -> &str {
    let uri = uri.split_once(':').map_or(uri, |(_, r)| r);
    uri.split(['@', ';', '>']).next().unwrap_or(uri)
}

/// What a call cost, and who pays.
struct Bill {
    cost: i64,
    currency: String,
    user: Option<Uuid>,
}

impl From<Cdr> for Bill {
    fn from(c: Cdr) -> Bill {
        Bill { cost: c.cost.minor_units, currency: serde_json::json!(c.cost.currency).as_str().unwrap_or_default().to_string(), user: c.user_id }
    }
}

/// The calls that began between two times, newest first; if `extension` is given, only those it
/// made or was called on.
pub async fn calls(
    store: &dyn Store,
    tenant: Uuid,
    from: Option<Timestamp>,
    to: Option<Timestamp>,
    extension: Option<&str>,
) -> Result<String, StoreError> {
    let after = |t: Timestamp| from.is_none_or(|f| t >= f);
    let newest = || Some("newest".to_string());

    let mut bills: HashMap<Uuid, Bill> = HashMap::new();
    let mut cursor = newest();
    while cursor.is_some() {
        let page = store.list_cdrs(tenant, PAGE, cursor).await?;
        // Written when a call ends, so everything before `from` belongs to calls that are too.
        cursor = page.next_cursor.filter(|_| page.items.last().is_some_and(|c| after(c.base.created_at)));
        bills.extend(page.items.into_iter().map(|c| (c.call_id, c.into())));
    }

    let mut names: HashMap<Uuid, String> = HashMap::new();
    let mut out = String::from("Started,Direction,From,To,Result,Seconds,Cost,Currency,Person\r\n");
    let mut cursor = newest();
    while cursor.is_some() {
        let page = store.list_calls(tenant, PAGE, cursor).await?;
        cursor = page.next_cursor.filter(|_| page.items.last().is_some_and(|c| after(c.base.created_at)));
        for c in page.items {
            let (a, b) = (number(&c.from_ref), number(&c.to_ref));
            let began = c.base.created_at;
            if !after(began) || to.is_some_and(|t| began >= t) || extension.is_some_and(|e| e != a && e != b) {
                continue;
            }
            let talked = match (c.answered_at, c.ended_at) {
                (Some(a), Some(e)) => (e.into_offset() - a.into_offset()).whole_seconds().max(0),
                _ => 0,
            };
            let bill = bills.get(&c.base.id);
            let person = match bill.and_then(|b| b.user) {
                Some(u) => {
                    if let std::collections::hash_map::Entry::Vacant(e) = names.entry(u) {
                        e.insert(store.get_user(tenant, u).await?.map(|u| u.display_name).unwrap_or_default());
                    }
                    names[&u].as_str()
                }
                None => "",
            };
            let word = |v: serde_json::Value| v.as_str().unwrap_or_default().to_string();
            let _ = write!(
                out,
                "{},{},{},{},{},{talked},",
                began,
                word(serde_json::json!(c.direction)),
                field(a),
                field(b),
                if c.answered_at.is_some() { "ANSWERED".into() } else { word(serde_json::json!(c.state)) },
            );
            let _ = match bill {
                Some(b) => write!(out, "{}.{:02},{},", b.cost / 100, b.cost % 100, b.currency),
                None => write!(out, "0.00,,"),
            };
            let _ = write!(out, "{}\r\n", field(person));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::field;

    #[test]
    fn nothing_is_a_formula() {
        assert_eq!(field("+14155550100"), "+14155550100");
        assert_eq!(field("=1+1"), "'=1+1");
        assert_eq!(field("+cmd|x"), "'+cmd|x");
        assert_eq!(field("a,\"b\""), "\"a,\"\"b\"\"\"");
    }
}
