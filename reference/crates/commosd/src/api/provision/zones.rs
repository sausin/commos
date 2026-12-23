//! What makers other than Yealink and Grandstream call the time zones. Their phones know a zone by a code
//! of their own, and keep its rules for summer time themselves.
//!
//! Only zones are here whose rules have not changed since those lists were written: a phone would show the
//! wrong time in the others. Some are given the code of another place that has the same time all year.

/// A zone's name, Snom's code, and Fanvil's (quarters of an hour from UTC, and which of its places there,
/// counted from 1). Empty or 0 where that maker has no fitting one.
const ZONES: &[(&str, &str, (i32, u32))] = &[
    ("Pacific/Honolulu", "USA-10", (-40, 1)),
    ("America/Anchorage", "USA-9", (-36, 1)),
    ("America/Los_Angeles", "USA-8", (-32, 3)),
    ("America/Vancouver", "CAN-8", (-32, 1)),
    ("America/Denver", "USA-7", (-28, 3)),
    ("America/Edmonton", "CAN-7", (-28, 1)),
    ("America/Phoenix", "USA2-7", (-28, 4)),
    ("America/Chicago", "USA-6", (-24, 4)),
    ("America/Winnipeg", "CAN-6", (-24, 1)),
    ("America/Regina", "CAN2-6", (0, 0)),
    ("America/Mexico_City", "CAN2-6", (0, 0)),
    ("America/New_York", "USA-5", (-20, 4)),
    ("America/Detroit", "USA-5", (-20, 4)),
    ("America/Toronto", "CAN-5", (-20, 2)),
    ("America/Halifax", "CAN-4", (-16, 2)),
    ("Atlantic/Bermuda", "BMU-4", (-16, 5)),
    ("America/Port_of_Spain", "TTB-4", (-16, 7)),
    ("America/St_Johns", "CAN-3.5", (-14, 1)),
    ("America/Argentina/Buenos_Aires", "", (-12, 2)),
    ("America/Sao_Paulo", "BRA2-3", (-12, 3)),
    ("Etc/UTC", "", (0, 1)),
    ("UTC", "", (0, 1)),
    ("Europe/Dublin", "IRL-0", (0, 4)),
    ("Europe/Lisbon", "PRT-0", (0, 5)),
    ("Atlantic/Canary", "ESP-0", (0, 6)),
    ("Europe/London", "GBR-0", (0, 7)),
    ("Africa/Lagos", "WAT+1", (0, 0)),
    ("Europe/Tirane", "ALB+1", (4, 1)),
    ("Europe/Vienna", "AUT+1", (4, 2)),
    ("Europe/Brussels", "BEL+1", (4, 3)),
    ("Europe/Madrid", "ESP+1", (4, 6)),
    ("Europe/Zagreb", "HRV+1", (4, 7)),
    ("Europe/Prague", "CZE+1", (4, 8)),
    ("Europe/Copenhagen", "DNK+1", (4, 9)),
    ("Europe/Paris", "FRA+1", (4, 10)),
    ("Europe/Berlin", "GER+1", (4, 11)),
    ("Europe/Budapest", "HUN+1", (4, 12)),
    ("Europe/Rome", "ITA+1", (4, 13)),
    ("Europe/Luxembourg", "LUX+1", (4, 14)),
    ("Europe/Skopje", "MAK+1", (4, 15)),
    ("Europe/Amsterdam", "NLD+1", (4, 16)),
    ("Europe/Oslo", "NOR+1", (4, 11)),
    ("Europe/Warsaw", "POL+1", (4, 11)),
    ("Europe/Bratislava", "SVK+1", (4, 11)),
    ("Europe/Stockholm", "SWE+1", (4, 11)),
    ("Europe/Zurich", "CHE+1", (4, 11)),
    ("Europe/Gibraltar", "GIB+1", (4, 11)),
    ("Europe/Belgrade", "YUG+1", (4, 11)),
    ("Europe/Sofia", "BGR+2", (8, 4)),
    ("Europe/Tallinn", "EST+2", (8, 1)),
    ("Europe/Helsinki", "FIN+2", (8, 2)),
    ("Europe/Athens", "GRC+2", (8, 4)),
    ("Europe/Riga", "LVA+2", (8, 7)),
    ("Europe/Vilnius", "LVA+2", (8, 7)),
    ("Europe/Bucharest", "ROU+2", (8, 11)),
    ("Africa/Nairobi", "EAT+3", (12, 1)),
    ("Europe/Istanbul", "EAT+3", (12, 1)),
    ("Europe/Moscow", "EAT+3", (12, 1)),
    ("Asia/Riyadh", "EAT+3", (12, 1)),
    ("Asia/Karachi", "PAK+5", (20, 3)),
    ("Asia/Kolkata", "IND+5.5", (22, 1)),
    ("Asia/Calcutta", "IND+5.5", (22, 1)),
    ("Asia/Colombo", "IND+5.5", (22, 1)),
    ("Asia/Kathmandu", "", (23, 1)),
    ("Asia/Yangon", "", (26, 1)),
    ("Asia/Bangkok", "THA+7", (28, 2)),
    ("Asia/Jakarta", "THA+7", (28, 2)),
    ("Asia/Ho_Chi_Minh", "THA+7", (28, 2)),
    ("Asia/Shanghai", "SGP+8", (32, 1)),
    ("Asia/Hong_Kong", "SGP+8", (32, 2)),
    ("Asia/Taipei", "SGP+8", (32, 2)),
    ("Asia/Singapore", "SGP+8", (32, 2)),
    ("Asia/Kuala_Lumpur", "SGP+8", (32, 2)),
    ("Asia/Manila", "SGP+8", (32, 2)),
    ("Australia/Perth", "AUS+8", (32, 3)),
    ("Asia/Seoul", "JPN+9", (36, 1)),
    ("Asia/Tokyo", "JPN+9", (36, 2)),
    ("Australia/Adelaide", "", (38, 1)),
    ("Australia/Darwin", "", (38, 2)),
    ("Australia/Sydney", "", (40, 1)),
    ("Australia/Melbourne", "", (40, 1)),
    ("Australia/Brisbane", "", (40, 2)),
    ("Australia/Hobart", "", (40, 3)),
    ("Pacific/Auckland", "NZL+12", (48, 1)),
];

pub(super) fn snom(zone: &str) -> Option<&'static str> {
    ZONES.iter().find(|z| z.0 == zone).map(|z| z.1).filter(|c| !c.is_empty())
}

pub(super) fn fanvil(zone: &str) -> Option<(i32, u32)> {
    ZONES.iter().find(|z| z.0 == zone).map(|z| z.2).filter(|(_, place)| *place > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::{civil::date, tz::TimeZone};

    #[test]
    fn the_codes_have_the_hours_of_the_zone() {
        for (name, code, (quarters, place)) in ZONES {
            let zone = TimeZone::get(name).unwrap_or_else(|_| panic!("{name}"));
            let at = |month| date(2026, month, 1).at(0, 0, 0, 0).to_zoned(zone.clone()).unwrap().offset().seconds();
            let standard = at(1).min(at(7));
            if *place > 0 {
                assert_eq!(quarters * 900, standard, "{name}");
            }
            if let Some(i) = code.rfind(['+', '-']) {
                assert_eq!((code[i..].parse::<f32>().unwrap() * 3600.0) as i32, standard, "{name}");
            }
        }
    }
}
