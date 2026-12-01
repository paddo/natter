use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::blocking::Client;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

use crate::graph::{check, encode, graph_token, snippet, GRAPH};

// Graph adds an attachment under 3 MB inline; at or above it the upload-session flow is required.
const SMALL_ATTACH_LIMIT: u64 = 3 * 1024 * 1024;
// Graph rejects a single attachment larger than this.
const MAX_ATTACH: u64 = 150 * 1024 * 1024;
// Graph's per-PUT ceiling for an attachment upload session is 4 MB.
const UPLOAD_CHUNK: usize = 4 * 1024 * 1024;
// Large attachment transfers need more than the client-wide timeout.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(300);

// Other people control subjects, names and bodies, so strip control characters (bar tab and
// newline) before printing: a mail could otherwise inject terminal escape sequences.
fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
        .collect()
}

fn only_graph(url: &str) -> Result<&str> {
    if url.starts_with("https://graph.microsoft.com/") {
        Ok(url)
    } else {
        bail!("refusing a pagination link that is not on graph.microsoft.com")
    }
}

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
    fn display(&self) -> String {
        let Some(a) = &self.email_address else {
            return String::new();
        };
        let name = a.name.as_deref().filter(|n| !n.is_empty());
        match (name, a.address.as_deref()) {
            (Some(n), Some(addr)) => format!("{n} <{addr}>"),
            (Some(n), None) => n.to_string(),
            (None, Some(addr)) => addr.to_string(),
            (None, None) => String::new(),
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
        encode(folder)
    );
    let mut shown = 0;
    loop {
        let page: MessageList = check(client.get(&url).bearer_auth(&token).send()?)?.json()?;
        for m in page.value {
            let unread = if m.is_read == Some(false) { '*' } else { ' ' };
            let att = if m.has_attachments == Some(true) { '+' } else { ' ' };
            let when = m.received.unwrap_or_default().replacen('T', " ", 1);
            let who = m.from.map(|f| f.display()).unwrap_or_default();
            println!(
                "{unread}{att} {:16.16}  {:26.26}  {:44.44}  {}",
                clean(&when),
                clean(&who),
                clean(&m.subject.unwrap_or_default()),
                m.id
            );
            shown += 1;
            if shown >= count {
                return Ok(());
            }
        }
        match page.next {
            Some(n) => url = only_graph(&n)?.to_string(),
            None => return Ok(()),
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
        encode(id)
    );
    let m: MessageFull = check(
        client
            .get(&url)
            .bearer_auth(&token)
            .header("Prefer", "outlook.body-content-type=\"text\"")
            .send()?,
    )?
    .json()?;
    println!("From:    {}", clean(&m.from.map(|f| f.display()).unwrap_or_default()));
    println!("To:      {}", clean(&joined(m.to)));
    let cc = joined(m.cc);
    if !cc.is_empty() {
        println!("Cc:      {}", clean(&cc));
    }
    let bcc = joined(m.bcc);
    if !bcc.is_empty() {
        println!("Bcc:     {}", clean(&bcc));
    }
    println!("Date:    {}", clean(&m.received.unwrap_or_default().replacen('T', " ", 1)));
    println!("Subject: {}", clean(&m.subject.unwrap_or_default()));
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

pub fn send(
    client: &Client,
    to: &[String],
    cc: &[String],
    bcc: &[String],
    subject: &str,
    body: &str,
    attach: &[PathBuf],
) -> Result<()> {
    let token = graph_token(client)?;
    let message = json!({
        "subject": subject,
        "body": { "contentType": "text", "content": body },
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

pub fn reply(client: &Client, id: &str, body: &str, all: bool, attach: &[PathBuf]) -> Result<()> {
    let token = graph_token(client)?;
    if attach.is_empty() {
        let verb = if all { "replyAll" } else { "reply" };
        check(
            client
                .post(format!("{GRAPH}/me/messages/{}/{verb}", encode(id)))
                .bearer_auth(&token)
                .json(&json!({ "comment": body }))
                .send()?,
        )?;
    } else {
        // createReply(All) returns a draft that already quotes the original beneath the comment.
        let verb = if all { "createReplyAll" } else { "createReply" };
        let draft: Created = check(
            client
                .post(format!("{GRAPH}/me/messages/{}/{verb}", encode(id)))
                .bearer_auth(&token)
                .json(&json!({ "comment": body }))
                .send()?,
        )?
        .json()?;
        finish_draft(client, &token, &draft.id, attach)?;
    }
    println!("Replied.");
    Ok(())
}

// Add the attachments and send; on any failure delete the half-built draft so it does not linger.
fn finish_draft(client: &Client, token: &str, draft_id: &str, attach: &[PathBuf]) -> Result<()> {
    let result = (|| {
        for p in attach {
            add_attachment(client, token, draft_id, p)?;
        }
        send_draft(client, token, draft_id)
    })();
    if result.is_err() {
        let _ = client
            .delete(format!("{GRAPH}/me/messages/{}", encode(draft_id)))
            .bearer_auth(token)
            .send();
    }
    result
}

// The /send action takes no body, but Graph still requires a Content-Length, and reqwest sends none
// for a bodyless POST, so set it explicitly.
fn send_draft(client: &Client, token: &str, draft_id: &str) -> Result<()> {
    check(
        client
            .post(format!("{GRAPH}/me/messages/{}/send", encode(draft_id)))
            .bearer_auth(token)
            .header("Content-Length", "0")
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
    fn is_file(&self) -> bool {
        self.odata_type.as_deref() == Some("#microsoft.graph.fileAttachment")
    }
}

fn fetch_attachments(client: &Client, token: &str, id: &str) -> Result<Vec<AttachmentHead>> {
    let mut url = format!(
        "{GRAPH}/me/messages/{}/attachments?$select=id,name,size,contentType",
        encode(id)
    );
    let mut all = Vec::new();
    loop {
        let page: AttachmentList = check(client.get(&url).bearer_auth(token).send()?)?.json()?;
        all.extend(page.value);
        match page.next {
            Some(n) => url = only_graph(&n)?.to_string(),
            None => return Ok(all),
        }
    }
}

pub fn attachments(client: &Client, id: &str) -> Result<()> {
    let token = graph_token(client)?;
    for a in fetch_attachments(client, &token, id)? {
        println!(
            "{:>9}  {:28.28}  {:40.40}  {}",
            a.size.unwrap_or(0),
            clean(&a.content_type.unwrap_or_default()),
            clean(&a.name.unwrap_or_default()),
            a.id
        );
    }
    Ok(())
}

// Keep only the final path component of an attacker-named attachment, so a download cannot escape
// the output directory; an empty, "." or ".." name falls back to a fixed stem.
fn safe_name(name: Option<&str>, fallback: &str) -> String {
    name.and_then(|n| Path::new(n).file_name())
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty() && *n != "." && *n != "..")
        .unwrap_or(fallback)
        .to_string()
}

fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let stem = Path::new(name).file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    let ext = Path::new(name).extension().and_then(|s| s.to_str());
    for i in 1.. {
        let cand = match ext {
            Some(e) => format!("{stem} ({i}).{e}"),
            None => format!("{stem} ({i})"),
        };
        let p = dir.join(cand);
        if !p.exists() {
            return p;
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
            println!("skipping non-file attachment: {}", clean(a.name.as_deref().unwrap_or(&a.id)));
            continue;
        }
        let bytes = check(
            client
                .get(format!(
                    "{GRAPH}/me/messages/{}/attachments/{}/$value",
                    encode(id),
                    encode(&a.id)
                ))
                .bearer_auth(&token)
                .timeout(TRANSFER_TIMEOUT)
                .send()?,
        )?
        .bytes()?;
        let name = safe_name(a.name.as_deref(), &format!("attachment-{n}"));
        let path = unique_path(out, &name);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .with_context(|| format!("writing {}", path.display()))?;
        file.write_all(&bytes)?;
        println!("{}  ({} bytes)", path.display(), bytes.len());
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
    if size < SMALL_ATTACH_LIMIT {
        check(
            client
                .post(format!("{GRAPH}/me/messages/{}/attachments", encode(msg_id)))
                .bearer_auth(token)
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
        let chunk = bytes[start..end].to_vec();
        let len = chunk.len();
        let resp = client
            .put(&session.upload_url)
            .timeout(TRANSFER_TIMEOUT)
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", len.to_string())
            .header("Content-Range", format!("bytes {}-{}/{}", start, end - 1, total))
            .body(chunk)
            .send()
            .map_err(reqwest::Error::without_url)?;
        if !resp.status().is_success() {
            let status = resp.status();
            bail!("attachment upload failed {status}: {}", snippet(&resp.text().unwrap_or_default()));
        }
        if end == total && resp.status() == reqwest::StatusCode::ACCEPTED {
            bail!("the attachment upload did not complete");
        }
        start = end;
    }
    Ok(())
}
