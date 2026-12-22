use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use reqwest::{
    blocking::{Client, Response},
    header::{CONTENT_TYPE, LOCATION},
};
use serde::Deserialize;
use std::{
    collections::HashSet,
    fs,
    io::{self, Write},
    ops::ControlFlow,
    path::Path,
    time::Duration,
};

use crate::chat::{fetch_chats, instant, resolve_chat};
use crate::graph::{check, clean, encode, graph_token, one_line, pages, path_id, SendGraph, GRAPH};
use crate::mail::{create_unique, safe_name};

// Graph's largest page of chat messages.
const PAGE: u32 = 50;
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Deserialize)]
struct Message {
    id: String,
    #[serde(rename = "createdDateTime")]
    created: Option<String>,
    #[serde(rename = "lastEditedDateTime")]
    edited: Option<String>,
    #[serde(rename = "deletedDateTime")]
    deleted: Option<String>,
    from: Option<Sender>,
    body: Option<Body>,
    #[serde(default)]
    attachments: Vec<Attachment>,
    #[serde(rename = "eventDetail")]
    event: Option<EventDetail>,
}

#[derive(Deserialize)]
struct Sender {
    user: Option<Identity>,
    application: Option<Identity>,
}

#[derive(Deserialize)]
struct Identity {
    #[serde(rename = "displayName")]
    display_name: Option<String>,
}

#[derive(Deserialize)]
struct Body {
    #[serde(rename = "contentType")]
    content_type: Option<String>,
    content: Option<String>,
}

impl Body {
    fn is_html(&self) -> bool {
        self.content_type.as_deref() != Some("text")
    }
}

#[derive(Deserialize)]
struct Attachment {
    #[serde(rename = "contentType")]
    content_type: Option<String>,
    #[serde(rename = "contentUrl")]
    content_url: Option<String>,
    name: Option<String>,
    content: Option<String>,
}

#[derive(Deserialize)]
struct EventDetail {
    #[serde(rename = "@odata.type")]
    odata_type: Option<String>,
}

// A quoted reply carries the quoted message's preview and sender as a JSON string.
#[derive(Deserialize)]
struct Quote {
    #[serde(rename = "messagePreview")]
    preview: Option<String>,
    #[serde(rename = "messageSender")]
    sender: Option<Sender>,
}

impl Message {
    fn sender(&self) -> String {
        self.from
            .as_ref()
            .and_then(|f| f.user.as_ref().or(f.application.as_ref()))
            .and_then(|i| i.display_name.clone())
            .unwrap_or_else(|| "(unknown)".to_string())
    }

    fn files(&self) -> impl Iterator<Item = &Attachment> {
        self.attachments
            .iter()
            .filter(|a| a.content_type.as_deref() == Some("reference"))
    }

    fn images(&self) -> Vec<String> {
        match &self.body {
            Some(b) if b.is_html() => hosted_images(b.content.as_deref().unwrap_or("")),
            _ => Vec::new(),
        }
    }
}

fn fetch_messages(client: &Client, token: &str, chat_id: &str, count: u32) -> Result<Vec<Message>> {
    let url = format!(
        "{GRAPH}/chats/{}/messages?$top={}&$orderby=createdDateTime%20desc",
        encode(chat_id),
        count.min(PAGE)
    );
    let mut all = Vec::new();
    let mut seen = HashSet::new();
    pages(client, token, url, None, |page: Vec<Message>| {
        // Graph paging can return a message on more than one page; keep the first of each id.
        for m in page {
            if seen.insert(m.id.clone()) {
                all.push(m);
            }
        }
        if all.len() >= count as usize {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })?;
    all.truncate(count as usize);
    Ok(all)
}

pub fn read(client: &Client, chat: &str, count: u32) -> Result<()> {
    let token = graph_token(client)?;
    let id = resolve_chat(client, &token, chat)?;
    let mut messages = fetch_messages(client, &token, &id, count)?;
    messages.reverse();
    let mut stdout = io::stdout().lock();
    for m in &messages {
        match stdout.write_all(render(m).as_bytes()) {
            // A reader such as `head` that stops early is not an error.
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
            other => other?,
        }
    }
    Ok(())
}

pub fn unread(client: &Client, count: u32) -> Result<()> {
    let token = graph_token(client)?;
    let chats = fetch_chats(client, &token)?;
    let mut separate = false;
    for c in chats.iter().filter(|c| c.is_unread()) {
        if separate {
            println!();
        }
        println!("{}", c.line());
        separate = true;
        match fetch_messages(client, &token, &c.id, count) {
            Ok(messages) => {
                let out: String = unread_messages(messages, c.last_read()).iter().map(render).collect();
                print!("{out}");
                separate = !out.ends_with("\n\n");
            }
            Err(e) => eprintln!("{}", one_line(&format!("Error: {}: {e:#}", c.id))),
        }
    }
    if !chats.iter().any(|c| c.is_unread()) {
        println!("no unread messages");
    }
    Ok(())
}

fn unread_messages(mut messages: Vec<Message>, read: Option<&str>) -> Vec<Message> {
    if let Some(read) = read {
        messages.retain(|m| m.created.as_deref().is_some_and(|c| instant(c) > instant(read)));
    }
    messages.reverse();
    messages
}

fn when(at: Option<&str>) -> String {
    let at = at.unwrap_or_default();
    one_line(at.get(..16).unwrap_or(at)).replacen('T', " ", 1)
}

fn render(m: &Message) -> String {
    let mut out = String::new();
    if let Some(kind) = m.event.as_ref().and_then(|e| e.odata_type.as_deref()) {
        out.push_str(&format!(
            "{}  [{}]  #{}\n",
            when(m.created.as_deref()),
            event_name(kind),
            one_line(&m.id)
        ));
        return out;
    }
    let edited = if m.edited.is_some() { "  (edited)" } else { "" };
    out.push_str(&format!(
        "{}  {}  #{}{edited}\n",
        when(m.created.as_deref()),
        one_line(&m.sender()),
        one_line(&m.id)
    ));
    if m.deleted.is_some() {
        out.push_str("  [deleted]\n\n");
        return out;
    }
    for a in &m.attachments {
        let label = match a.content_type.as_deref() {
            Some("messageReference") => "",
            Some("forwardedMessageReference") => "forwarded ",
            _ => continue,
        };
        match a
            .content
            .as_deref()
            .and_then(|c| serde_json::from_str::<Quote>(c).ok())
        {
            Some(q) => {
                let who = q
                    .sender
                    .as_ref()
                    .and_then(|f| f.user.as_ref().or(f.application.as_ref()))
                    .and_then(|i| i.display_name.as_deref())
                    .filter(|w| !w.is_empty())
                    .map(|w| format!("{}: ", one_line(w)))
                    .unwrap_or_default();
                let preview = one_line(q.preview.as_deref().unwrap_or_default());
                out.push_str(&format!("  > {label}{who}{preview}\n"));
            }
            None => out.push_str(&format!("  > [{label}message]\n")),
        }
    }
    let text = match &m.body {
        Some(b) if b.is_html() => html_to_text(b.content.as_deref().unwrap_or("")),
        Some(b) => b.content.clone().unwrap_or_default(),
        None => String::new(),
    };
    for line in clean(&text).lines() {
        out.push_str(&format!("  {line}\n"));
    }
    for a in m.files() {
        out.push_str(&format!(
            "  [file] {}\n",
            one_line(a.name.as_deref().unwrap_or("(no name)"))
        ));
    }
    for a in &m.attachments {
        match a.content_type.as_deref() {
            Some("reference" | "messageReference" | "forwardedMessageReference") => {}
            Some(t) if t.starts_with("application/vnd.microsoft.card.") => {
                out.push_str("  [card]\n")
            }
            other => out.push_str(&format!(
                "  [{}]\n",
                one_line(other.unwrap_or("attachment"))
            )),
        }
    }
    out.push('\n');
    out
}

fn event_name(odata_type: &str) -> String {
    let core = odata_type
        .trim_start_matches("#microsoft.graph.")
        .trim_end_matches("EventMessageDetail");
    let mut words = String::new();
    for c in core.chars() {
        if c.is_uppercase() && !words.is_empty() {
            words.push(' ');
        }
        words.extend(c.to_lowercase());
    }
    one_line(&words)
}

// A pasted image is a hosted content the body's <img src> points at. Only its id is taken: the URL is
// rebuilt for this chat and message, so a sender cannot point the token at another Graph path.
fn hosted_images(html: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut rest = html;
    while let Some(i) = rest.find('<') {
        rest = &rest[i + 1..];
        if let Some(comment) = rest.strip_prefix("!--") {
            rest = comment.split_once("-->").map_or("", |(_, after)| after);
            continue;
        }
        let end = tag_end(rest).unwrap_or(rest.len());
        let tag = &rest[..end];
        rest = &rest[end..];
        let name_end = tag
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(tag.len());
        if !tag[..name_end].eq_ignore_ascii_case("img") {
            continue;
        }
        let Some(src) = attr(tag, "src") else {
            continue;
        };
        let Some(after) = src
            .strip_prefix(GRAPH)
            .and_then(|p| p.split_once("/hostedContents/"))
        else {
            continue;
        };
        let Some(id) = after.1.strip_suffix("/$value") else {
            continue;
        };
        if after.0.starts_with("/chats/")
            && !id.is_empty()
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+/=_-".contains(c))
            && !ids.contains(&id.to_string())
        {
            ids.push(id.to_string());
        }
    }
    ids
}

// The tag's closing '>', skipping any inside quoted attribute values.
fn tag_end(s: &str) -> Option<usize> {
    let mut quote = None;
    for (i, c) in s.char_indices() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None, '>') => return Some(i),
            _ => {}
        }
    }
    None
}

pub fn html_to_text(html: &str) -> String {
    let mut out = String::new();
    let mut href: Vec<Option<String>> = Vec::new();
    let mut link_text = Vec::new();
    let mut pre = 0usize;
    let mut quote = 0usize;
    let mut cell = 0usize;
    let mut rest = html;
    while !rest.is_empty() {
        if let Some(comment) = rest.strip_prefix("<!--") {
            rest = comment.split_once("-->").map_or("", |(_, after)| after);
            continue;
        }
        if let Some(stripped) = rest.strip_prefix('<') {
            if !stripped.starts_with(|c: char| c.is_ascii_alphabetic() || c == '/' || c == '!') {
                push_text(&mut out, "<", pre > 0, quote);
                rest = stripped;
                continue;
            }
            let Some(end) = tag_end(stripped) else {
                push_text(&mut out, &decode_entities(rest), pre > 0, quote);
                break;
            };
            let tag = &stripped[..end];
            rest = &stripped[end + 1..];
            let closing = tag.starts_with('/');
            let name: String = tag
                .trim_start_matches('/')
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect::<String>()
                .to_ascii_lowercase();
            if !closing && (name == "style" || name == "script") {
                let close = format!("</{name}");
                let at = rest.to_ascii_lowercase().find(&close).unwrap_or(rest.len());
                rest = &rest[at..];
                continue;
            }
            match (name.as_str(), closing) {
                ("br", _) => newline(&mut out, quote),
                ("td" | "th", false) => cell += 1,
                ("p" | "div", _) if cell > 0 => {
                    if !out.is_empty() && !out.ends_with([' ', '\t', '\n']) {
                        out.push(' ');
                    }
                }
                (
                    "p" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "tr" | "ul" | "ol"
                    | "table",
                    _,
                ) => block(&mut out, quote),
                ("li", false) => {
                    block(&mut out, quote);
                    if !out.ends_with("- ") {
                        out.push_str("- ");
                    }
                }
                ("li", true) => block(&mut out, quote),
                ("td" | "th", true) => {
                    cell = cell.saturating_sub(1);
                    let trimmed = out.trim_end_matches(' ').len();
                    out.truncate(trimmed);
                    out.push('\t');
                }
                ("pre" | "codeblock", false) => {
                    block(&mut out, quote);
                    pre += 1;
                }
                ("pre" | "codeblock", true) => {
                    pre = pre.saturating_sub(1);
                    block(&mut out, quote);
                }
                ("blockquote", false) => {
                    block(&mut out, quote);
                    quote += 1;
                    block(&mut out, quote);
                }
                ("blockquote", true) => {
                    quote = quote.saturating_sub(1);
                    block(&mut out, quote);
                }
                ("img" | "emoji" | "customemoji", false) => {
                    let alt = attr(tag, "alt")
                        .map(|a| one_line(&a))
                        .filter(|a| !a.is_empty() && a != "image");
                    let emoji = name != "img"
                        || attr(tag, "itemtype").is_some_and(|t| t.ends_with("/Emoji"));
                    match (emoji, alt) {
                        (true, Some(a)) => out.push_str(&a),
                        (_, Some(a)) => out.push_str(&format!("[image: {a}]")),
                        _ => out.push_str("[image]"),
                    }
                }
                ("a", false) => {
                    href.push(attr(tag, "href").map(|h| one_line(&h)));
                    link_text.push(out.len());
                }
                ("a", true) => {
                    if let (Some(Some(url)), Some(start)) = (href.pop(), link_text.pop()) {
                        let shown = out.get(start..).unwrap_or("").trim().to_string();
                        if (url.starts_with("http://") || url.starts_with("https://"))
                            && shown != url
                        {
                            out.push_str(&format!(" ({url})"));
                        }
                    }
                }
                _ => {}
            }
        } else {
            let end = rest.find('<').unwrap_or(rest.len());
            push_text(&mut out, &decode_entities(&rest[..end]), pre > 0, quote);
            rest = &rest[end..];
        }
    }
    tidy(&out)
}

fn push_text(out: &mut String, text: &str, pre: bool, quote: usize) {
    if pre {
        for (i, line) in text.split('\n').enumerate() {
            if i > 0 {
                newline(out, quote);
            }
            out.push_str(line);
        }
        return;
    }
    let mut last_space =
        out.ends_with(' ') || out.ends_with('\n') || out.ends_with('\t') || out.is_empty();
    for c in text.chars() {
        if c.is_whitespace() && c != '\u{a0}' {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(if c == '\u{a0}' { ' ' } else { c });
            last_space = false;
        }
    }
}

fn newline(out: &mut String, quote: usize) {
    out.push('\n');
    out.push_str(&quote_prefix(quote));
}

fn block(out: &mut String, quote: usize) {
    let line_start = out.rfind('\n').map_or(0, |i| i + 1);
    let line = &out[line_start..];
    if line.trim_start_matches("> ") == "- " {
        return;
    }
    if blank(line) {
        out.truncate(line_start);
        out.push_str(&quote_prefix(quote));
    } else {
        newline(out, quote);
    }
}

// Quotes nested deeper than this keep the same prefix, so a hostile body cannot grow the output
// with the square of its nesting.
const MAX_QUOTE: usize = 5;

fn quote_prefix(quote: usize) -> String {
    "> ".repeat(quote.min(MAX_QUOTE))
}

fn blank(line: &str) -> bool {
    let mut rest = line.trim_end();
    while let Some(r) = rest.strip_prefix("> ") {
        rest = r;
    }
    rest.is_empty() || rest == ">"
}

fn tidy(text: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for line in text.lines().map(str::trim_end) {
        if blank(line) && out.last().is_none_or(|l| blank(l)) {
            continue;
        }
        out.push(line);
    }
    while out.last().is_some_and(|l| blank(l)) {
        out.pop();
    }
    out.join("\n")
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let mut rest = tag
        .trim_start_matches('/')
        .trim_start_matches(|c: char| c.is_ascii_alphanumeric());
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '/');
        if rest.is_empty() {
            return None;
        }
        let key_end = rest
            .find(|c: char| c.is_whitespace() || c == '=' || c == '/')
            .unwrap_or(rest.len());
        let key = &rest[..key_end];
        rest = rest[key_end..].trim_start();
        let value = match rest.strip_prefix('=') {
            Some(after) => {
                let after = after.trim_start();
                let (value, tail) = match after.chars().next() {
                    Some(q @ ('"' | '\'')) => {
                        let body = &after[1..];
                        let end = body.find(q).unwrap_or(body.len());
                        (&body[..end], body.get(end + 1..).unwrap_or(""))
                    }
                    _ => {
                        let end = after.find(char::is_whitespace).unwrap_or(after.len());
                        (&after[..end], &after[end..])
                    }
                };
                rest = tail;
                Some(value)
            }
            None => None,
        };
        if key.eq_ignore_ascii_case(name) {
            return Some(decode_entities(value.unwrap_or("")));
        }
        if key_end == 0 && value.is_none() {
            rest = rest.get(1..).unwrap_or("");
        }
    }
}

fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest
            .char_indices()
            .take_while(|(i, _)| *i < 12)
            .find(|(_, c)| *c == ';')
            .map(|(i, _)| i)
        else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some('\u{a0}'),
            _ => entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

// Graph reads a sharing URL as a share id: "u!" and the URL in unpadded base64url.
fn share_id(url: &str) -> String {
    format!("u!{}", URL_SAFE_NO_PAD.encode(url))
}

pub fn download(client: &Client, chat: &str, message_id: &str, out: &Path) -> Result<()> {
    let token = graph_token(client)?;
    let chat_id = resolve_chat(client, &token, chat)?;
    let message_url = format!(
        "{GRAPH}/chats/{}/messages/{}",
        encode(&chat_id),
        path_id(message_id)?
    );
    let m: Message = check(client.get(&message_url).bearer_auth(&token).send_graph()?)?.json()?;
    let files: Vec<&Attachment> = m.files().collect();
    let images = m.images();
    if files.is_empty() && images.is_empty() {
        bail!(
            "message {} has no file or image to download",
            one_line(message_id)
        );
    }
    fs::create_dir_all(out).with_context(|| format!("creating {}", out.display()))?;
    let mut failures = Vec::new();
    for (n, a) in files.iter().enumerate() {
        let name = safe_name(a.name.as_deref(), &format!("file-{}", n + 1));
        let result = (|| -> Result<()> {
            let url = a
                .content_url
                .as_deref()
                .ok_or_else(|| anyhow!("{} has no address", one_line(&name)))?;
            save(out, &name, shared_file(client, &token, url)?)
        })();
        if let Err(e) = result {
            failures.push(one_line(&format!("{e:#}")));
        }
    }
    for (n, id) in images.iter().enumerate() {
        let result = (|| -> Result<()> {
            let resp = check(
                client
                    .get(format!("{message_url}/hostedContents/{}/$value", encode(id)))
                    .bearer_auth(&token)
                    .timeout(TRANSFER_TIMEOUT)
                    .send_graph()?,
            )?;
            let ext = match resp
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
            {
                Some(t) if t.starts_with("image/png") => "png",
                Some(t) if t.starts_with("image/jpeg") => "jpg",
                Some(t) if t.starts_with("image/gif") => "gif",
                _ => "bin",
            };
            save(
                out,
                &format!("image-{}-{}.{ext}", safe_name(Some(message_id), "message"), n + 1),
                resp,
            )
        })();
        if let Err(e) = result {
            failures.push(one_line(&format!("{e:#}")));
        }
    }
    if !failures.is_empty() {
        bail!(
            "{} item(s) could not be downloaded:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }
    Ok(())
}

// A chat file lives in its sender's OneDrive or SharePoint. Graph answers /content with a redirect to a
// short-lived pre-authenticated address, which is fetched without the token so it never leaves Graph.
// That address authorises on its own, so it MUST NOT reach an error message.
fn shared_file(client: &Client, token: &str, url: &str) -> Result<Response> {
    let resp = client
        .get(format!(
            "{GRAPH}/shares/{}/driveItem/content",
            share_id(url)
        ))
        .bearer_auth(token)
        .timeout(TRANSFER_TIMEOUT)
        .send_graph()
        .map_err(reqwest::Error::without_url)?;
    if !resp.status().is_redirection() {
        return check(resp);
    }
    let to = resp
        .headers()
        .get(LOCATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| anyhow!("Graph redirected without a location"))?
        .to_string();
    if !to.starts_with("https://") {
        bail!("refusing a download address that is not https");
    }
    let resp = client
        .get(&to)
        .timeout(TRANSFER_TIMEOUT)
        .send_graph()
        .map_err(|e| e.without_url())?;
    if !resp.status().is_success() {
        bail!("the file's download address returned {}", resp.status());
    }
    Ok(resp)
}

// Streams to a new file and removes it if the transfer fails, so no partial file is left.
fn save(dir: &Path, name: &str, mut resp: Response) -> Result<()> {
    let (path, mut file) = create_unique(dir, name)?;
    let shown = one_line(&path.display().to_string());
    match io::copy(&mut resp, &mut file) {
        Ok(bytes) => {
            println!("{shown}  ({bytes} bytes)");
            Ok(())
        }
        Err(e) => {
            drop(file);
            let _ = fs::remove_file(&path);
            Err(anyhow!(
                "downloading {shown} failed: {}",
                one_line(&e.to_string())
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(json: &str) -> Message {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn unread_messages_are_newer_than_the_read_time_oldest_first() {
        let newest_first = || {
            ["2026-12-08T04:42:22Z", "2026-12-08T04:42:21.991Z", "2026-12-08T04:42:21.990Z", "2026-12-08T04:42:20.5Z"]
                .iter()
                .enumerate()
                .map(|(i, at)| message(&format!(r#"{{"id":"{i}","createdDateTime":"{at}"}}"#)))
                .chain([message(r#"{"id":"4"}"#)])
                .collect::<Vec<_>>()
        };
        let ids = |read| {
            unread_messages(newest_first(), read)
                .iter()
                .map(|m| m.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(Some("2026-12-08T04:42:21.99Z")), ["1", "0"]);
        assert_eq!(ids(Some("2026-12-08T04:42:22.000Z")), Vec::<String>::new());
        assert_eq!(ids(Some("2026-12-08T04:42:20Z")), ["3", "2", "1", "0"]);
        assert_eq!(ids(None), ["4", "3", "2", "1", "0"]);
    }

    #[test]
    fn paragraphs_breaks_and_entities() {
        assert_eq!(
            html_to_text(
                "<p>Hi&nbsp;team</p>\n<p>a &amp; b &lt;c&gt; &#39;q&#x27;</p><p>one<br>two</p>"
            ),
            "Hi team\na & b <c> 'q'\none\ntwo"
        );
    }

    #[test]
    fn whitespace_collapses_outside_pre_and_survives_inside() {
        assert_eq!(
            html_to_text("<p>a   \n  b</p><pre>  x\n    y</pre>"),
            "a b\n  x\n    y"
        );
    }

    #[test]
    fn lists_quotes_and_tables() {
        assert_eq!(
            html_to_text("<ul><li>one</li><li>two</li></ul>"),
            "- one\n- two"
        );
        assert_eq!(
            html_to_text("<blockquote><p>quoted</p></blockquote><p>reply</p>"),
            "> quoted\nreply"
        );
        assert_eq!(
            html_to_text("<table><tr><td>a</td><td>b</td></tr></table>"),
            "a\tb"
        );
    }

    #[test]
    fn links_images_mentions_and_attachment_markers() {
        assert_eq!(
            html_to_text("<a href=\"https://x.test/a\">the doc</a>"),
            "the doc (https://x.test/a)"
        );
        assert_eq!(
            html_to_text("<a href=\"https://x.test/a\">https://x.test/a</a>"),
            "https://x.test/a"
        );
        assert_eq!(
            html_to_text("<p><img src=\"x\" alt=\"image\"></p>"),
            "[image]"
        );
        assert_eq!(html_to_text("<emoji alt=\"😀\"></emoji> hi"), "😀 hi");
        assert_eq!(
            html_to_text("<at id=\"0\">Grace</at> ok<attachment id=\"1\"></attachment>"),
            "Grace ok"
        );
    }

    #[test]
    fn broken_markup_and_unknown_entities_do_not_panic() {
        assert_eq!(
            html_to_text("a < b and &bogus; &#xZZ; &"),
            "a < b and &bogus; &#xZZ; &"
        );
        assert_eq!(html_to_text("<p>tail <b"), "tail <b");
        assert_eq!(html_to_text(""), "");
        assert_eq!(html_to_text("<p>é 中文 &#128512;</p>"), "é 中文 😀");
    }

    #[test]
    fn bare_angle_brackets_survive_as_text() {
        assert_eq!(html_to_text("a < b > c"), "a < b > c");
        assert_eq!(html_to_text("<p>x < y</p>"), "x < y");
    }

    #[test]
    fn attr_reads_quoted_and_bare_values_only_as_whole_names() {
        assert_eq!(
            attr("img data-alt=\"no\" alt='yes'", "alt").as_deref(),
            Some("yes")
        );
        assert_eq!(
            attr("a href=https://x.test/b title=t", "href").as_deref(),
            Some("https://x.test/b")
        );
        assert_eq!(attr("img src=\"x\"", "alt"), None);
    }

    #[test]
    fn event_names_read_as_words() {
        assert_eq!(
            event_name("#microsoft.graph.callEndedEventMessageDetail"),
            "call ended"
        );
        assert_eq!(
            event_name("#microsoft.graph.membersJoinedEventMessageDetail"),
            "members joined"
        );
    }

    #[test]
    fn hosted_images_take_only_ids_of_hosted_content_paths() {
        let html = "<p><img src=\"https://graph.microsoft.com/v1.0/chats/c/messages/1/hostedContents/aWQ9eA==/$value\" alt='image'></p>\
            <img src='https://graph.microsoft.com/v1.0/chats/c/messages/1/hostedContents/aWQ9eA==/$value'>\
            <img src=\"https://graph.microsoft.com/v1.0/hostedContents/../me/messages\">\
            <img src=\"https://graph.microsoft.com/v1.0/me/drive/root/children?x=/hostedContents/y/$value\">\
            <img src=\"https://evil.test/v1.0/chats/c/messages/1/hostedContents/z/$value\">\
            <div data-src=\"https://graph.microsoft.com/v1.0/chats/c/messages/1/hostedContents/q/$value\"></div>";
        assert_eq!(hosted_images(html), vec!["aWQ9eA=="]);
    }

    #[test]
    fn a_closing_bracket_inside_a_quoted_attribute_stays_in_the_tag() {
        assert_eq!(
            html_to_text("<img alt=\"a>b\"> after"),
            "[image: a>b] after"
        );
        assert_eq!(
            html_to_text("<a href=\"https://x.test/?q=a>b\">t</a>"),
            "t (https://x.test/?q=a>b)"
        );
    }

    #[test]
    fn a_link_cut_by_a_quote_does_not_panic_on_multibyte_text() {
        let out = html_to_text("<blockquote><a href=\"https://x\"></blockquote>中文</a>");
        assert!(out.contains("中文"), "{out}");
    }

    #[test]
    fn nested_quotes_leave_no_empty_quote_lines_and_cap_their_depth() {
        assert_eq!(
            html_to_text("<blockquote><blockquote><p>a</p></blockquote></blockquote><p>b</p>"),
            "> > a\nb"
        );
        let deep = format!(
            "{}x{}",
            "<blockquote>".repeat(50),
            "</blockquote>".repeat(50)
        );
        assert_eq!(html_to_text(&deep), format!("{}x", "> ".repeat(MAX_QUOTE)));
    }

    #[test]
    fn attr_ignores_names_inside_other_values_and_takes_the_first_real_one() {
        assert_eq!(
            attr(
                "a title=\"x href=https://evil.test \" href=\"https://good.test/y\"",
                "href"
            )
            .as_deref(),
            Some("https://good.test/y")
        );
        assert_eq!(
            attr("a href=\"\" href=\"https://evil.test\"", "href").as_deref(),
            Some("")
        );
        assert_eq!(
            attr("img alt = 'spaced' src=x", "alt").as_deref(),
            Some("spaced")
        );
        assert_eq!(attr("input disabled alt=y", "alt").as_deref(), Some("y"));
    }

    #[test]
    fn a_newline_in_alt_or_href_cannot_forge_a_line() {
        let out = html_to_text("<img alt=\"&#10;[file] secret.pdf&#10;\">");
        assert!(!out.contains('\n'), "{out}");
        let out = html_to_text("<a href=\"https://x.test/&#10;[file] y\">t</a>");
        assert!(!out.contains('\n'), "{out}");
    }

    #[test]
    fn angle_bracket_text_and_list_paragraphs_survive() {
        assert_eq!(html_to_text("<p>&gt;&gt;&gt;</p><p>&gt;</p>"), ">>>");
        assert_eq!(
            html_to_text("<ul><li><p>one</p></li><li><p>two</p></li></ul>"),
            "- one\n- two"
        );
    }

    #[test]
    fn code_blocks_keep_lines_and_custom_emoji_show_their_name() {
        assert_eq!(
            html_to_text("<codeblock class=\"x\"><code>  a\n    b</code></codeblock>"),
            "  a\n    b"
        );
        assert_eq!(
            html_to_text("<customemoji alt=\"approved\"></customemoji>"),
            "approved"
        );
    }

    #[test]
    fn comments_styles_emoji_cells_and_empty_items() {
        assert_eq!(
            html_to_text("<!-- don't --><p>shown</p><!--[if gte mso 9]><x>--><p>too</p>"),
            "shown\ntoo"
        );
        assert_eq!(html_to_text("<style>p { color: red }</style><p>x</p>"), "x");
        assert_eq!(
            html_to_text("<img itemtype=\"http://schema.skype.com/Emoji\" alt=\"👍\"> ok"),
            "👍 ok"
        );
        assert_eq!(
            html_to_text("<table><tr><td><p>A</p></td>\n<td><p>B</p></td></tr></table>"),
            "A\tB"
        );
        assert_eq!(html_to_text("<ul><li></li><li>two</li></ul>"), "- two");
        assert_eq!(hosted_images("<!-- '<img src=\"x\"> --><imgx src=\"https://graph.microsoft.com/v1.0/chats/c/messages/1/hostedContents/a/$value\">"), Vec::<String>::new());
    }

    #[test]
    fn a_text_body_is_shown_as_written() {
        let m = message(
            r#"{"id":"5","createdDateTime":"2026-12-02T00:35:00Z","from":{"user":{"displayName":"Bot"}},
            "body":{"contentType":"text","content":"use Vec<T> &amp; <b>\nline two"}}"#,
        );
        let out = render(&m);
        assert!(
            out.contains("  use Vec<T> &amp; <b>\n  line two\n"),
            "{out}"
        );
        assert!(m.images().is_empty());
    }

    #[test]
    fn share_id_is_unpadded_base64url() {
        assert_eq!(
            share_id("https://a.test/?x=1"),
            "u!aHR0cHM6Ly9hLnRlc3QvP3g9MQ"
        );
    }

    #[test]
    fn render_shows_sender_quote_files_and_strips_escapes() {
        let m = message(
            r#"{"id":"17","createdDateTime":"2024-05-06T07:08:09.123Z","from":{"user":{"displayName":"Grace\u001b[2J"}},
            "body":{"content":"<attachment id=\"9\"></attachment><p>see \u001b[31mthis</p>"},
            "attachments":[{"contentType":"messageReference","content":"{\"messagePreview\":\"earlier\",\"messageSender\":{\"user\":{\"displayName\":\"Ada\"}}}"},
                           {"contentType":"reference","name":"slides.pptx","contentUrl":"https://x.sharepoint.com/f"}]}"#,
        );
        let out = render(&m);
        assert!(!out.contains('\u{1b}'), "{out}");
        assert!(out.starts_with("2024-05-06 07:08  Grace[2J  #17\n"), "{out}");
        assert!(out.contains("  > Ada: earlier\n"), "{out}");
        assert!(out.contains("  see [31mthis\n"), "{out}");
        assert!(out.contains("  [file] slides.pptx\n"), "{out}");
    }

    #[test]
    fn render_labels_forwarded_messages_and_cards() {
        let m = message(
            r#"{"id":"4","createdDateTime":"2026-12-02T00:35:00Z","from":{"user":{"displayName":"A"}},"body":{"content":""},
            "attachments":[{"contentType":"forwardedMessageReference","content":"{\"messagePreview\":\"fwd text\"}"},
                           {"contentType":"forwardedMessageReference","content":"not json"},
                           {"contentType":"application/vnd.microsoft.card.adaptive","content":"{}"}]}"#,
        );
        let out = render(&m);
        assert!(out.contains("  > forwarded fwd text\n"), "{out}");
        assert!(out.contains("  > [forwarded message]\n"), "{out}");
        assert!(out.contains("  [card]\n"), "{out}");
    }

    #[test]
    fn entity_lookahead_respects_multibyte_characters() {
        assert_eq!(decode_entities("a &—— b &amp;"), "a &—— b &");
        assert_eq!(decode_entities("&💚💚💚💚;"), "&💚💚💚💚;");
    }

    #[test]
    fn render_marks_events_deleted_and_edited() {
        let event = message(
            r##"{"id":"1","createdDateTime":"2026-12-02T00:32:00Z","eventDetail":{"@odata.type":"#microsoft.graph.callEndedEventMessageDetail"}}"##,
        );
        assert_eq!(render(&event), "2026-12-02 00:32  [call ended]  #1\n");
        let gone = message(
            r#"{"id":"2","createdDateTime":"2026-12-02T00:33:00Z","deletedDateTime":"2026-12-02T00:34:00Z","from":{"user":{"displayName":"A"}},"body":{"content":"secret"}}"#,
        );
        assert_eq!(render(&gone), "2026-12-02 00:33  A  #2\n  [deleted]\n\n");
        let edited = message(
            r#"{"id":"3","createdDateTime":"2026-12-02T00:35:00Z","lastEditedDateTime":"2026-12-02T00:36:00Z","from":{"application":{"displayName":"Bot"}},"body":{"content":"<p>x</p>"}}"#,
        );
        assert!(render(&edited).starts_with("2026-12-02 00:35  Bot  #3  (edited)\n"));
    }
}
