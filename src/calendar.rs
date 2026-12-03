use anyhow::Result;
use reqwest::blocking::Client;
use serde::Deserialize;
use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::graph::{check, graph_token, one_line, only_graph, plain_to_html, to_html, GRAPH};

#[derive(Deserialize)]
struct EventPage {
    value: Vec<Event>,
    #[serde(rename = "@odata.nextLink")]
    next: Option<String>,
}

#[derive(Deserialize)]
struct Event {
    id: String,
    subject: Option<String>,
    start: Option<DateTimeTz>,
    #[serde(rename = "isOnlineMeeting")]
    is_online: Option<bool>,
    location: Option<Location>,
}

#[derive(Deserialize)]
struct DateTimeTz {
    #[serde(rename = "dateTime")]
    date_time: Option<String>,
}

#[derive(Deserialize)]
struct Location {
    #[serde(rename = "displayName")]
    display_name: Option<String>,
}

#[derive(Deserialize)]
struct CreatedEvent {
    #[serde(rename = "webLink")]
    web_link: Option<String>,
    #[serde(rename = "onlineMeeting")]
    online_meeting: Option<OnlineMeeting>,
}

#[derive(Deserialize)]
struct OnlineMeeting {
    #[serde(rename = "joinUrl")]
    join_url: Option<String>,
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// Seconds since the Unix epoch to an ISO-8601 UTC string, using Howard Hinnant's civil-date math,
// so the calendar window needs no date-time dependency.
fn epoch_to_iso(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let tod = secs.rem_euclid(86400);
    let (h, mi, s) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

// The date and time of an event's start, cut to the minute; the timezone is the mailbox one.
fn when(dt: Option<&str>) -> String {
    let dt = dt.unwrap_or_default();
    one_line(dt.get(..16).unwrap_or(dt)).replacen('T', " ", 1)
}

// The FOCI token has no MailboxSettings scope, so take the zone from the machine's /etc/localtime
// symlink (an IANA name Graph accepts); fall back to UTC.
fn tz_from_link(target: &str) -> Option<String> {
    let zone = target.rsplit_once("zoneinfo/").map(|(_, z)| z)?;
    let zone = zone
        .strip_prefix("posix/")
        .or_else(|| zone.strip_prefix("right/"))
        .unwrap_or(zone);
    (!zone.is_empty()).then(|| zone.to_string())
}

fn local_tz() -> String {
    std::fs::read_link("/etc/localtime")
        .ok()
        .and_then(|p| tz_from_link(&p.to_string_lossy()))
        .unwrap_or_else(|| "UTC".to_string())
}

pub fn list(client: &Client, days: u32) -> Result<()> {
    let token = graph_token(client)?;
    let tz = local_tz();
    let now = now_secs();
    let mut url = format!(
        "{GRAPH}/me/calendarView?startDateTime={}&endDateTime={}&$select=subject,start,location,isOnlineMeeting&$orderby=start/dateTime&$top=50",
        epoch_to_iso(now),
        epoch_to_iso(now + i64::from(days) * 86400)
    );
    let mut seen = HashSet::new();
    let mut seen_links = HashSet::new();
    loop {
        let page: EventPage = check(
            client
                .get(&url)
                .bearer_auth(&token)
                .header("Prefer", format!("outlook.timezone=\"{tz}\""))
                .send()?,
        )?
        .json()?;
        for e in page.value {
            if !seen.insert(e.id.clone()) {
                continue;
            }
            let tag = if e.is_online == Some(true) {
                "online".to_string()
            } else {
                e.location.and_then(|l| l.display_name).unwrap_or_default()
            };
            println!(
                "{:16}  {:40.40}  {:20.20}  {}",
                when(e.start.and_then(|s| s.date_time).as_deref()),
                one_line(e.subject.as_deref().unwrap_or("(no subject)")),
                one_line(&tag),
                e.id
            );
        }
        match page.next {
            Some(n) if seen_links.insert(n.clone()) => url = only_graph(&n)?.to_string(),
            _ => return Ok(()),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn create(
    client: &Client,
    subject: &str,
    start: &str,
    end: &str,
    attendees: &[String],
    online: bool,
    location: Option<&str>,
    body: Option<&str>,
    plain: bool,
    tz: Option<&str>,
) -> Result<()> {
    let token = graph_token(client)?;
    let tz = match tz {
        Some(t) => t.to_string(),
        None => local_tz(),
    };
    let mut event = serde_json::json!({
        "subject": subject,
        "start": { "dateTime": start, "timeZone": tz },
        "end": { "dateTime": end, "timeZone": tz },
    });
    if let Some(b) = body {
        let content = if plain { plain_to_html(b) } else { to_html(b) };
        event["body"] = serde_json::json!({ "contentType": "html", "content": content });
    }
    if let Some(l) = location {
        event["location"] = serde_json::json!({ "displayName": l });
    }
    if !attendees.is_empty() {
        event["attendees"] = attendees
            .iter()
            .map(|a| serde_json::json!({ "emailAddress": { "address": a }, "type": "required" }))
            .collect();
    }
    if online {
        event["isOnlineMeeting"] = serde_json::json!(true);
        event["onlineMeetingProvider"] = serde_json::json!("teamsForBusiness");
    }
    let created: CreatedEvent = check(
        client
            .post(format!("{GRAPH}/me/events"))
            .bearer_auth(&token)
            .json(&event)
            .send()?,
    )?
    .json()?;
    println!("Created.{}", created.web_link.map(|l| format!(" {l}")).unwrap_or_default());
    match created.online_meeting.and_then(|m| m.join_url) {
        Some(join) => println!("Join: {join}"),
        None if online => eprintln!("warning: an online meeting was requested but Graph returned no join link"),
        None => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_to_iso_matches_known_instant() {
        assert_eq!(epoch_to_iso(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(epoch_to_iso(0), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn tz_from_link_reads_iana_name() {
        assert_eq!(
            tz_from_link("/var/db/timezone/zoneinfo/Australia/Sydney").as_deref(),
            Some("Australia/Sydney")
        );
        assert_eq!(
            tz_from_link("/usr/share/zoneinfo/posix/Europe/Paris").as_deref(),
            Some("Europe/Paris")
        );
        assert_eq!(
            tz_from_link("/mnt/zoneinfo/usr/share/zoneinfo/Asia/Tokyo").as_deref(),
            Some("Asia/Tokyo")
        );
        assert_eq!(tz_from_link("/x/zoneinfo/"), None);
        assert_eq!(tz_from_link("/etc/localtime"), None);
    }

    #[test]
    fn when_cuts_to_the_minute() {
        assert_eq!(when(Some("2026-12-05T14:00:00.0000000")), "2026-12-05 14:00");
        assert_eq!(when(None), "");
    }
}
