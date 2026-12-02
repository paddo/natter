use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use reqwest::{blocking::Client, header::LOCATION, StatusCode};
use serde::Deserialize;
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    time::Duration,
};

use crate::chat::resolve_chat;
use crate::graph::{check, clean, encode, graph_token, one_line, only_graph, GRAPH};
use crate::mail::{safe_name, unique_path};

// Graph's largest page of chat messages.
const PAGE: u32 = 50;
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Deserialize)]
struct MessagePage {
    value: Vec<Message>,
    #[serde(rename = "@odata.nextLink")]
    next: Option<String>,
}

#[derive(Deserialize)]
struct Message {
    id: String,
    #[serde(rename = "createdDateTime")]
    created: Option<String>,
    #[serde(rename = "lastEditedDateTime")]
    edited: Option<String>,
    #[serde(rename = "deletedDateTime")]
    deleted: Option<String>,
    from: Option<From>,
    body: Option<Body>,
    #[serde(default)]
    attachments: Vec<Attachment>,
    #[serde(rename = "eventDetail")]
    event: Option<EventDetail>,
}

#[derive(Deserialize)]
struct From {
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
    content: Option<String>,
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
    sender: Option<From>,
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
        hosted_images(
            self.body
                .as_ref()
                .and_then(|b| b.content.as_deref())
                .unwrap_or(""),
        )
    }
}

fn fetch_messages(client: &Client, token: &str, chat_id: &str, count: u32) -> Result<Vec<Message>> {
    let mut url = format!(
        "{GRAPH}/chats/{}/messages?$top={}&$orderby=createdDateTime%20desc",
        encode(chat_id),
        count.min(PAGE)
    );
    let mut all = Vec::new();
    loop {
        let page: MessagePage = check(client.get(&url).bearer_auth(token).send()?)?.json()?;
        all.extend(page.value);
        if all.len() >= count as usize {
            all.truncate(count as usize);
            return Ok(all);
        }
        match page.next {
            Some(n) => url = only_graph(&n)?.to_string(),
            None => return Ok(all),
        }
    }
}

pub fn read(client: &Client, chat: &str, count: u32) -> Result<()> {
    let token = graph_token(client)?;
    let id = resolve_chat(client, &token, chat)?;
    let mut messages = fetch_messages(client, &token, &id, count)?;
    messages.reverse();
    for m in &messages {
        print!("{}", render(m));
    }
    Ok(())
}

fn when(at: Option<&str>) -> String {
    let at = at.unwrap_or_default();
    one_line(at.get(..16).unwrap_or(at)).replacen('T', " ", 1)
}

fn render(m: &Message) -> String {
    let mut out = String::new();
    if let Some(kind) = m.event.as_ref().and_then(|e| e.odata_type.as_deref()) {
        out.push_str(&format!(
            "{}  [{}]\n",
            when(m.created.as_deref()),
            event_name(kind)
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
    let text = html_to_text(
        m.body
            .as_ref()
            .and_then(|b| b.content.as_deref())
            .unwrap_or(""),
    );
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

// "#microsoft.graph.callEndedEventMessageDetail" reads as "call ended".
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

// Inline images are hosted contents whose Graph URL the body's <img src> carries.
fn hosted_images(html: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let mut rest = html;
    while let Some(i) = rest.find("src=\"") {
        rest = &rest[i + 5..];
        let Some(end) = rest.find('"') else { break };
        let url = decode_entities(&rest[..end]);
        if url.starts_with(GRAPH) && url.contains("/hostedContents/") {
            urls.push(url);
        }
        rest = &rest[end..];
    }
    urls
}

// Teams sends message bodies as HTML. Blocks and <br> become line breaks, list items get a dash, an
// image shows as [image], a link keeps its address, and <attachment> markers are dropped because
// the attachments are listed after the text.
pub fn html_to_text(html: &str) -> String {
    let mut out = String::new();
    let mut href: Vec<Option<String>> = Vec::new();
    let mut link_text = Vec::new();
    let mut pre = 0usize;
    let mut quote = 0usize;
    let mut rest = html;
    while !rest.is_empty() {
        if let Some(stripped) = rest.strip_prefix('<') {
            let Some(end) = stripped.find('>') else {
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
            match (name.as_str(), closing) {
                ("br", _) => newline(&mut out, quote),
                (
                    "p" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "tr" | "ul" | "ol"
                    | "table",
                    _,
                ) => block(&mut out, quote),
                ("li", false) => {
                    block(&mut out, quote);
                    out.push_str("- ");
                }
                ("li", true) => block(&mut out, quote),
                ("td" | "th", true) => out.push('\t'),
                ("pre", false) => {
                    block(&mut out, quote);
                    pre += 1;
                }
                ("pre", true) => {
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
                ("img" | "emoji", false) => {
                    let alt = attr(tag, "alt").filter(|a| !a.is_empty() && a != "image");
                    match (name.as_str(), alt) {
                        ("emoji", Some(a)) => out.push_str(&a),
                        (_, Some(a)) => out.push_str(&format!("[image: {a}]")),
                        _ => out.push_str("[image]"),
                    }
                }
                ("a", false) => {
                    href.push(attr(tag, "href"));
                    link_text.push(out.len());
                }
                ("a", true) => {
                    if let (Some(Some(url)), Some(start)) = (href.pop(), link_text.pop()) {
                        let shown = out[start.min(out.len())..].trim().to_string();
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
    let mut last_space = out.ends_with(' ') || out.ends_with('\n') || out.is_empty();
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
    out.push_str(&"> ".repeat(quote));
}

fn block(out: &mut String, quote: usize) {
    let prefix = "> ".repeat(quote);
    let line_start = out.rfind('\n').map_or(0, |i| i + 1);
    if out[line_start..]
        .trim()
        .trim_start_matches('>')
        .trim()
        .is_empty()
    {
        out.truncate(line_start);
        out.push_str(&prefix);
    } else {
        newline(out, quote);
    }
}

// Trim each line's end and keep at most one blank line in a row.
fn tidy(text: &str) -> String {
    let mut out = Vec::new();
    for line in text.lines().map(str::trim_end) {
        if line.trim_start_matches('>').trim().is_empty()
            && out
                .last()
                .is_none_or(|l: &&str| l.trim_start_matches('>').trim().is_empty())
        {
            continue;
        }
        out.push(line);
    }
    while out
        .last()
        .is_some_and(|l| l.trim_start_matches('>').trim().is_empty())
    {
        out.pop();
    }
    out.join("\n")
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find(&format!("{name}=")) {
        let at = from + i;
        from = at + name.len() + 1;
        if at > 0 && !lower.as_bytes()[at - 1].is_ascii_whitespace() {
            continue;
        }
        let value = &tag[from..];
        let (quote, value) = match value.chars().next() {
            Some(q @ ('"' | '\'')) => (Some(q), &value[1..]),
            _ => (None, value),
        };
        let end = match quote {
            Some(q) => value.find(q).unwrap_or(value.len()),
            None => value.find(char::is_whitespace).unwrap_or(value.len()),
        };
        return Some(decode_entities(&value[..end]));
    }
    None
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
    let m: Message = check(
        client
            .get(format!(
                "{GRAPH}/chats/{}/messages/{}",
                encode(&chat_id),
                encode(message_id)
            ))
            .bearer_auth(&token)
            .send()?,
    )?
    .json()?;
    let files: Vec<&Attachment> = m.files().collect();
    let images = m.images();
    if files.is_empty() && images.is_empty() {
        bail!(
            "message {} has no file or image to download",
            one_line(message_id)
        );
    }
    fs::create_dir_all(out).with_context(|| format!("creating {}", out.display()))?;
    for (n, a) in files.iter().enumerate() {
        let url = a.content_url.as_deref().ok_or_else(|| {
            anyhow!(
                "{} has no address",
                one_line(a.name.as_deref().unwrap_or("a file"))
            )
        })?;
        let bytes = shared_file(client, &token, url)?;
        save(
            out,
            &safe_name(a.name.as_deref(), &format!("file-{n}")),
            &bytes,
        )?;
    }
    for (n, url) in images.iter().enumerate() {
        let resp = check(
            client
                .get(only_graph(url)?)
                .bearer_auth(&token)
                .timeout(TRANSFER_TIMEOUT)
                .send()?,
        )?;
        let ext = match resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
        {
            Some(t) if t.starts_with("image/png") => "png",
            Some(t) if t.starts_with("image/jpeg") => "jpg",
            Some(t) if t.starts_with("image/gif") => "gif",
            _ => "bin",
        };
        let bytes = resp.bytes()?;
        save(
            out,
            &format!(
                "image-{}-{}.{ext}",
                safe_name(Some(message_id), "message"),
                n + 1
            ),
            &bytes,
        )?;
    }
    Ok(())
}

// A chat file lives in its sender's OneDrive or SharePoint. Graph answers /content with a redirect to a
// short-lived pre-authenticated address, which is fetched without the token so it never leaves Graph.
fn shared_file(client: &Client, token: &str, url: &str) -> Result<Vec<u8>> {
    let resp = client
        .get(format!(
            "{GRAPH}/shares/{}/driveItem/content",
            share_id(url)
        ))
        .bearer_auth(token)
        .timeout(TRANSFER_TIMEOUT)
        .send()?;
    if resp.status() == StatusCode::FOUND
        || resp.status() == StatusCode::SEE_OTHER
        || resp.status() == StatusCode::TEMPORARY_REDIRECT
    {
        let to = resp
            .headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| anyhow!("Graph redirected without a location"))?
            .to_string();
        if !to.starts_with("https://") {
            bail!("refusing a download address that is not https");
        }
        return Ok(check(client.get(&to).timeout(TRANSFER_TIMEOUT).send()?)?
            .bytes()?
            .to_vec());
    }
    Ok(check(resp)?.bytes()?.to_vec())
}

fn save(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let path = unique_path(dir, name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .with_context(|| format!("writing {}", one_line(&path.display().to_string())))?;
    file.write_all(bytes)?;
    println!(
        "{}  ({} bytes)",
        one_line(&path.display().to_string()),
        bytes.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(json: &str) -> Message {
        serde_json::from_str(json).unwrap()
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
    fn hosted_images_keep_only_graph_urls() {
        let html = "<img src=\"https://graph.microsoft.com/v1.0/chats/c/messages/1/hostedContents/aWQ=/$value\"><img src=\"https://evil.test/hostedContents/x\">";
        assert_eq!(
            hosted_images(html),
            vec!["https://graph.microsoft.com/v1.0/chats/c/messages/1/hostedContents/aWQ=/$value"]
        );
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
        assert_eq!(render(&event), "2026-12-02 00:32  [call ended]\n");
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
