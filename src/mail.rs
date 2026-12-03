use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::blocking::Client;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

use crate::graph::{
    check, clean, encode, graph_token, one_line, only_graph, path_id, plain_to_html, snippet, to_html,
    GRAPH,
};

// Graph adds an attachment under 3 MB inline; at or above it the upload-session flow is required.
const SMALL_ATTACH_LIMIT: u64 = 3 * 1024 * 1024;
// Graph rejects a single attachment larger than this.
const MAX_ATTACH: u64 = 150 * 1024 * 1024;
// Graph's per-PUT ceiling for an attachment upload session is 4 MB.
const UPLOAD_CHUNK: usize = 4 * 1024 * 1024;
// Large attachment transfers and a slow send need more than the client-wide timeout.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Deserialize)]
struct EmailAddress {
    name: Option<String>,
    address: Option<String>,
}

#[derive(Deserialize)]
struct Recipient {
    #[serde(rename = "emailAddress")]
    email_address: Option<EmailAddress>,
}

impl Recipient {
    // Full form for message headers. Angle brackets are stripped from the sender-controlled name so
    // it cannot forge an address in front of the real one.
    fn display(&self) -> String {
        let Some(a) = &self.email_address else {
            return String::new();
        };
        let name = a
            .name
            .as_deref()
            .map(|n| n.replace(['<', '>'], "").trim().to_string())
            .filter(|n| !n.is_empty());
        match (name.as_deref(), a.address.as_deref()) {
            (Some(n), Some(addr)) => format!("{n} <{addr}>"),
            (Some(n), None) => n.to_string(),
            (None, Some(addr)) => addr.to_string(),
            (None, None) => String::new(),
        }
    }

    // Address-first for the list column, where truncation could otherwise hide a spoofed address
    // behind a display name.
    fn short(&self) -> String {
        match &self.email_address {
            Some(a) => a.address.clone().or_else(|| a.name.clone()).unwrap_or_default(),
            None => String::new(),
        }
    }
}

#[derive(Deserialize)]
struct MessageList {
    value: Vec<MessageHead>,
    #[serde(rename = "@odata.nextLink")]
    next: Option<String>,
}

#[derive(Deserialize)]
struct MessageHead {
    id: String,
    subject: Option<String>,
    #[serde(rename = "receivedDateTime")]
    received: Option<String>,
    from: Option<Recipient>,
    #[serde(rename = "isRead")]
    is_read: Option<bool>,
    #[serde(rename = "hasAttachments")]
    has_attachments: Option<bool>,
}

pub fn list(client: &Client, folder: &str, count: u32) -> Result<()> {
    let token = graph_token(client)?;
    let per = count.clamp(1, 1000);
    let mut url = format!(
        "{GRAPH}/me/mailFolders/{}/messages?$top={per}&$select=id,subject,receivedDateTime,from,isRead,hasAttachments&$orderby=receivedDateTime%20desc",
        path_id(folder)?
    );
    let mut shown = 0;
    let mut seen_links = HashSet::new();
    loop {
        let page: MessageList = check(client.get(&url).bearer_auth(&token).send()?)?.json()?;
        for m in page.value {
            let unread = if m.is_read == Some(false) { '*' } else { ' ' };
            let att = if m.has_attachments == Some(true) { '+' } else { ' ' };
            let when = m.received.unwrap_or_default().replacen('T', " ", 1);
            let who = m.from.map(|f| f.short()).unwrap_or_default();
            println!(
                "{unread}{att} {:16.16}  {:26}  {:44.44}  {}",
                one_line(&when),
                elide_head(&one_line(&who), 26),
                one_line(&m.subject.unwrap_or_default()),
                m.id
            );
            shown += 1;
            if shown >= count {
                return Ok(());
            }
        }
        match page.next {
            Some(n) if seen_links.insert(n.clone()) => url = only_graph(&n)?.to_string(),
            _ => return Ok(()),
        }
    }
}

#[derive(Deserialize)]
struct MessageFull {
    subject: Option<String>,
    from: Option<Recipient>,
    #[serde(rename = "toRecipients")]
    to: Option<Vec<Recipient>>,
    #[serde(rename = "ccRecipients")]
    cc: Option<Vec<Recipient>>,
    #[serde(rename = "bccRecipients")]
    bcc: Option<Vec<Recipient>>,
    #[serde(rename = "receivedDateTime")]
    received: Option<String>,
    #[serde(rename = "hasAttachments")]
    has_attachments: Option<bool>,
    body: Option<Body>,
}

#[derive(Deserialize)]
struct Body {
    content: String,
}

// Shorten to the last `max` characters so a padded-out spoof address keeps its domain visible.
fn elide_head(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        return s.to_string();
    }
    let tail: String = chars[chars.len() - (max - 1)..].iter().collect();
    format!("…{tail}")
}

fn joined(r: Option<Vec<Recipient>>) -> String {
    r.unwrap_or_default()
        .iter()
        .map(Recipient::display)
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn read(client: &Client, id: &str) -> Result<()> {
    let token = graph_token(client)?;
    let url = format!(
        "{GRAPH}/me/messages/{}?$select=subject,from,toRecipients,ccRecipients,bccRecipients,receivedDateTime,hasAttachments,body",
        path_id(id)?
    );
    let m: MessageFull = check(
        client
            .get(&url)
            .bearer_auth(&token)
            .header("Prefer", "outlook.body-content-type=\"text\"")
            .send()?,
    )?
    .json()?;
    println!("From:    {}", one_line(&m.from.map(|f| f.display()).unwrap_or_default()));
    println!("To:      {}", one_line(&joined(m.to)));
    let cc = joined(m.cc);
    if !cc.is_empty() {
        println!("Cc:      {}", one_line(&cc));
    }
    let bcc = joined(m.bcc);
    if !bcc.is_empty() {
        println!("Bcc:     {}", one_line(&bcc));
    }
    println!("Date:    {}", one_line(&m.received.unwrap_or_default().replacen('T', " ", 1)));
    println!("Subject: {}", one_line(&m.subject.unwrap_or_default()));
    if m.has_attachments == Some(true) {
        println!("Attachments: yes (natter mail attachments {id})");
    }
    println!();
    println!("{}", clean(&m.body.map(|b| b.content).unwrap_or_default()));
    Ok(())
}

fn recipients(addrs: &[String]) -> Vec<Value> {
    addrs
        .iter()
        .map(|a| json!({ "emailAddress": { "address": a } }))
        .collect()
}

#[derive(Deserialize)]
struct Created {
    id: String,
}

#[allow(clippy::too_many_arguments)] // a CLI command's distinct options; a struct would not help
pub fn send(
    client: &Client,
    to: &[String],
    cc: &[String],
    bcc: &[String],
    subject: &str,
    body: &str,
    attach: &[PathBuf],
    plain: bool,
) -> Result<()> {
    let token = graph_token(client)?;
    let (content_type, content) = if plain {
        ("text", body.to_string())
    } else {
        ("html", to_html(body))
    };
    let message = json!({
        "subject": subject,
        "body": { "contentType": content_type, "content": content },
        "toRecipients": recipients(to),
        "ccRecipients": recipients(cc),
        "bccRecipients": recipients(bcc),
    });
    if attach.is_empty() {
        check(
            client
                .post(format!("{GRAPH}/me/sendMail"))
                .bearer_auth(&token)
                .json(&json!({ "message": message, "saveToSentItems": true }))
                .send()?,
        )?;
    } else {
        let draft: Created = check(
            client
                .post(format!("{GRAPH}/me/messages"))
                .bearer_auth(&token)
                .json(&message)
                .send()?,
        )?
        .json()?;
        finish_draft(client, &token, &draft.id, attach)?;
    }
    println!("Sent.");
    Ok(())
}

pub fn reply(client: &Client, id: &str, body: &str, all: bool, attach: &[PathBuf], plain: bool) -> Result<()> {
    let token = graph_token(client)?;
    // The reply comment is dropped into an HTML body, so a --plain comment is escaped (runs of
    // spaces still collapse, as HTML does).
    let comment = if plain { plain_to_html(body) } else { to_html(body) };
    if attach.is_empty() {
        let verb = if all { "replyAll" } else { "reply" };
        check(
            client
                .post(format!("{GRAPH}/me/messages/{}/{verb}", path_id(id)?))
                .bearer_auth(&token)
                .json(&json!({ "comment": comment }))
                .send()?,
        )?;
    } else {
        // createReply(All) returns a draft that already quotes the original beneath the comment.
        let verb = if all { "createReplyAll" } else { "createReply" };
        let draft: Created = check(
            client
                .post(format!("{GRAPH}/me/messages/{}/{verb}", path_id(id)?))
                .bearer_auth(&token)
                .json(&json!({ "comment": comment }))
                .send()?,
        )?
        .json()?;
        finish_draft(client, &token, &draft.id, attach)?;
    }
    println!("Replied.");
    Ok(())
}

// Add the attachments, then send. Delete the draft only if an attachment fails: a failed send may
// have gone through, so deleting then could remove a message that was actually sent.
fn finish_draft(client: &Client, token: &str, draft_id: &str, attach: &[PathBuf]) -> Result<()> {
    for p in attach {
        if let Err(e) = add_attachment(client, token, draft_id, p) {
            let _ = client
                .delete(format!("{GRAPH}/me/messages/{}", encode(draft_id)))
                .bearer_auth(token)
                .send();
            return Err(e);
        }
    }
    send_draft(client, token, draft_id)
}

// The /send action takes no body, but Graph still requires a Content-Length, and reqwest sends none
// for a bodyless POST, so set it explicitly.
fn send_draft(client: &Client, token: &str, draft_id: &str) -> Result<()> {
    check(
        client
            .post(format!("{GRAPH}/me/messages/{}/send", encode(draft_id)))
            .bearer_auth(token)
            .header("Content-Length", "0")
            .timeout(TRANSFER_TIMEOUT)
            .send()?,
    )?;
    Ok(())
}

#[derive(Deserialize)]
struct AttachmentList {
    value: Vec<AttachmentHead>,
    #[serde(rename = "@odata.nextLink")]
    next: Option<String>,
}

#[derive(Deserialize)]
struct AttachmentHead {
    id: String,
    name: Option<String>,
    size: Option<u64>,
    #[serde(rename = "contentType")]
    content_type: Option<String>,
    #[serde(rename = "@odata.type")]
    odata_type: Option<String>,
}

impl AttachmentHead {
    // Only file attachments have a downloadable /$value; item and reference attachments 405. An
    // unknown or absent type is treated as a file so a type Graph later adds is not silently skipped.
    fn is_file(&self) -> bool {
        !matches!(
            self.odata_type.as_deref(),
            Some("#microsoft.graph.itemAttachment") | Some("#microsoft.graph.referenceAttachment")
        )
    }
}

fn fetch_attachments(client: &Client, token: &str, id: &str) -> Result<Vec<AttachmentHead>> {
    let mut url = format!(
        "{GRAPH}/me/messages/{}/attachments?$select=id,name,size,contentType",
        path_id(id)?
    );
    let mut all = Vec::new();
    let mut seen_links = HashSet::new();
    loop {
        let page: AttachmentList = check(client.get(&url).bearer_auth(token).send()?)?.json()?;
        all.extend(page.value);
        match page.next {
            Some(n) if seen_links.insert(n.clone()) => url = only_graph(&n)?.to_string(),
            _ => return Ok(all),
        }
    }
}

pub fn attachments(client: &Client, id: &str) -> Result<()> {
    let token = graph_token(client)?;
    for a in fetch_attachments(client, &token, id)? {
        println!(
            "{:>9}  {:28.28}  {:40.40}  {}",
            a.size.unwrap_or(0),
            one_line(&a.content_type.unwrap_or_default()),
            one_line(&a.name.unwrap_or_default()),
            a.id
        );
    }
    Ok(())
}

// Keep only the final path component of an attacker-named attachment, drop control characters and
// leading dots, so a download cannot escape the output directory or write a dotfile; an empty, "."
// or ".." name falls back to a fixed stem.
pub fn safe_name(name: Option<&str>, fallback: &str) -> String {
    let cleaned = name
        .and_then(|n| Path::new(n).file_name())
        .and_then(|n| n.to_str())
        .map(|n| {
            n.chars()
                .map(|c| if crate::graph::unsafe_char(c) { '_' } else { c })
                .collect::<String>()
        })
        .map(|n| n.trim_start_matches('.').to_string())
        .filter(|n| !n.is_empty() && n != "." && n != "..")
        .unwrap_or_else(|| fallback.to_string());
    truncate_name(&cleaned, 200)
}

// A file name is capped at 255 bytes on common file systems; stay well under it and keep the
// extension so the type is not lost.
fn truncate_name(name: &str, max_bytes: usize) -> String {
    if name.len() <= max_bytes {
        return name.to_string();
    }
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| e.len() <= 32)
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    let stem = &name[..name.len() - ext.len()];
    let mut end = max_bytes.saturating_sub(ext.len()).min(stem.len());
    while end > 0 && !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &stem[..end], ext)
}

// Creates the file exclusively, so a clash cannot overwrite; a taken name gets a numbered copy, and
// the loop retries past a name another writer claimed between the check and the create.
pub fn create_unique(dir: &Path, name: &str) -> Result<(PathBuf, fs::File)> {
    let stem = Path::new(name).file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    let ext = Path::new(name).extension().and_then(|s| s.to_str());
    for i in 0.. {
        let candidate = match (i, ext) {
            (0, _) => dir.join(name),
            (_, Some(e)) => dir.join(format!("{stem} ({i}).{e}")),
            (_, None) => dir.join(format!("{stem} ({i})")),
        };
        match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("writing {}", one_line(&candidate.display().to_string()))
                })
            }
        }
    }
    unreachable!()
}

pub fn download(client: &Client, id: &str, attachment: Option<&str>, out: &Path) -> Result<()> {
    let token = graph_token(client)?;
    let atts = fetch_attachments(client, &token, id)?;
    fs::create_dir_all(out).with_context(|| format!("creating {}", out.display()))?;
    let mut matched = false;
    for (n, a) in atts.iter().enumerate() {
        if let Some(want) = attachment {
            if want != a.id {
                continue;
            }
        }
        matched = true;
        if !a.is_file() {
            let label = one_line(a.name.as_deref().unwrap_or(&a.id));
            if attachment.is_some() {
                bail!("{label} is not a file attachment and cannot be downloaded");
            }
            println!("skipping non-file attachment: {label}");
            continue;
        }
        let bytes = check(
            client
                .get(format!(
                    "{GRAPH}/me/messages/{}/attachments/{}/$value",
                    path_id(id)?,
                    encode(&a.id)
                ))
                .bearer_auth(&token)
                .timeout(TRANSFER_TIMEOUT)
                .send()?,
        )?
        .bytes()?;
        let name = safe_name(a.name.as_deref(), &format!("attachment-{n}"));
        let (path, mut file) = create_unique(out, &name)?;
        if let Err(e) = file.write_all(&bytes) {
            drop(file);
            let _ = fs::remove_file(&path);
            return Err(e).with_context(|| format!("writing {}", one_line(&path.display().to_string())));
        }
        println!("{}  ({} bytes)", one_line(&path.display().to_string()), bytes.len());
    }
    if !matched {
        bail!("no matching attachment on that message");
    }
    Ok(())
}

fn add_attachment(client: &Client, token: &str, msg_id: &str, path: &Path) -> Result<()> {
    let size = fs::metadata(path)
        .with_context(|| format!("reading {}", path.display()))?
        .len();
    if size > MAX_ATTACH {
        bail!("{} is over Graph's 150 MB attachment limit", path.display());
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("attachment path has no file name: {}", path.display()))?;
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    if (bytes.len() as u64) < SMALL_ATTACH_LIMIT {
        check(
            client
                .post(format!("{GRAPH}/me/messages/{}/attachments", encode(msg_id)))
                .bearer_auth(token)
                .timeout(TRANSFER_TIMEOUT)
                .json(&json!({
                    "@odata.type": "#microsoft.graph.fileAttachment",
                    "name": name,
                    "contentBytes": STANDARD.encode(&bytes),
                }))
                .send()?,
        )?;
    } else {
        upload_attachment(client, token, msg_id, name, &bytes)?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct UploadSession {
    #[serde(rename = "uploadUrl")]
    upload_url: String,
}

fn upload_attachment(client: &Client, token: &str, msg_id: &str, name: &str, bytes: &[u8]) -> Result<()> {
    let session: UploadSession = check(
        client
            .post(format!(
                "{GRAPH}/me/messages/{}/attachments/createUploadSession",
                encode(msg_id)
            ))
            .bearer_auth(token)
            .json(&json!({
                "AttachmentItem": { "attachmentType": "file", "name": name, "size": bytes.len() }
            }))
            .send()?,
    )?
    .json()?;
    // The upload URL comes from an authenticated Graph response and carries its own token, so no
    // bearer is attached; a scheme check is all that is warranted.
    if !session.upload_url.starts_with("https://") {
        bail!("refusing a non-https upload url");
    }
    let total = bytes.len();
    let mut start = 0;
    while start < total {
        let end = (start + UPLOAD_CHUNK).min(total);
        let resp = client
            .put(&session.upload_url)
            .timeout(TRANSFER_TIMEOUT)
            .header("Content-Type", "application/octet-stream")
            .header("Content-Range", format!("bytes {}-{}/{}", start, end - 1, total))
            .body(bytes[start..end].to_vec())
            .send()
            .map_err(reqwest::Error::without_url)?;
        let status = resp.status();
        if !status.is_success() {
            bail!("attachment upload failed {status}: {}", snippet(&resp.text().unwrap_or_default()));
        }
        // Graph answers the final chunk with 201 Created; anything else means it is not done.
        if end == total && status != reqwest::StatusCode::CREATED {
            bail!("the attachment upload did not complete (status {status})");
        }
        start = end;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_name_strips_directories() {
        assert_eq!(safe_name(Some("../../etc/passwd"), "x"), "passwd");
        assert_eq!(safe_name(Some("/abs/f.txt"), "x"), "f.txt");
    }

    #[test]
    fn safe_name_drops_leading_dots_and_controls() {
        assert_eq!(safe_name(Some(".npmrc"), "x"), "npmrc");
        assert!(!safe_name(Some("a\u{1b}b.txt"), "x").contains('\u{1b}'));
    }

    #[test]
    fn safe_name_falls_back_on_empty_or_dots() {
        assert_eq!(safe_name(Some(".."), "fallback"), "fallback");
        assert_eq!(safe_name(None, "fallback"), "fallback");
    }

    #[test]
    fn safe_name_caps_length() {
        let long = "a".repeat(300);
        assert!(safe_name(Some(&long), "x").len() <= 200);
        let long_ext = format!("a.{}", "x".repeat(250));
        let name = safe_name(Some(&long_ext), "x");
        assert!(name.len() <= 200 && name.starts_with("a."), "{name}");
    }
}
