use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::blocking::Client;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{fs, path::{Path, PathBuf}};

use crate::graph::{check, encode, graph_token, snippet, GRAPH};

// Graph adds an attachment under 3 MB inline; at or above it the upload-session flow is required.
const SMALL_ATTACH_LIMIT: u64 = 3 * 1024 * 1024;
// An upload chunk must be a multiple of 320 KiB.
const UPLOAD_CHUNK: usize = 320 * 1024 * 15;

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
        match &self.email_address {
            Some(a) => a.name.clone().or_else(|| a.address.clone()).unwrap_or_default(),
            None => String::new(),
        }
    }
}

#[derive(Deserialize)]
struct MessageList {
    value: Vec<MessageHead>,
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
    let url = format!(
        "{GRAPH}/me/mailFolders/{}/messages?$top={count}&$select=id,subject,receivedDateTime,from,isRead,hasAttachments&$orderby=receivedDateTime%20desc",
        encode(folder)
    );
    let page: MessageList = check(client.get(&url).bearer_auth(&token).send()?)?.json()?;
    for m in page.value {
        let unread = if m.is_read == Some(false) { '*' } else { ' ' };
        let att = if m.has_attachments == Some(true) { '+' } else { ' ' };
        let when = m.received.unwrap_or_default().replacen('T', " ", 1);
        let who = m.from.map(|f| f.display()).unwrap_or_default();
        println!(
            "{unread}{att} {:16.16}  {:22.22}  {:44.44}  {}",
            when,
            who,
            m.subject.unwrap_or_default(),
            m.id
        );
    }
    Ok(())
}

#[derive(Deserialize)]
struct MessageFull {
    subject: Option<String>,
    from: Option<Recipient>,
    #[serde(rename = "toRecipients")]
    to: Option<Vec<Recipient>>,
    #[serde(rename = "ccRecipients")]
    cc: Option<Vec<Recipient>>,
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
        "{GRAPH}/me/messages/{}?$select=subject,from,toRecipients,ccRecipients,receivedDateTime,hasAttachments,body",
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
    println!("From:    {}", m.from.map(|f| f.display()).unwrap_or_default());
    println!("To:      {}", joined(m.to));
    let cc = joined(m.cc);
    if !cc.is_empty() {
        println!("Cc:      {cc}");
    }
    println!("Date:    {}", m.received.unwrap_or_default().replacen('T', " ", 1));
    println!("Subject: {}", m.subject.unwrap_or_default());
    if m.has_attachments == Some(true) {
        println!("Attachments: yes (natter mail attachments {id})");
    }
    println!();
    println!("{}", m.body.map(|b| b.content).unwrap_or_default());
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
        for p in attach {
            add_attachment(client, &token, &draft.id, p)?;
        }
        send_draft(client, &token, &draft.id)?;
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
        for p in attach {
            add_attachment(client, &token, &draft.id, p)?;
        }
        send_draft(client, &token, &draft.id)?;
    }
    println!("Replied.");
    Ok(())
}

// The /send action takes no body, but Graph still requires a Content-Length, so send an empty one.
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
}

#[derive(Deserialize)]
struct AttachmentHead {
    id: String,
    name: Option<String>,
    size: Option<u64>,
    #[serde(rename = "contentType")]
    content_type: Option<String>,
}

pub fn attachments(client: &Client, id: &str) -> Result<()> {
    let token = graph_token(client)?;
    let url = format!(
        "{GRAPH}/me/messages/{}/attachments?$select=id,name,size,contentType",
        encode(id)
    );
    let page: AttachmentList = check(client.get(&url).bearer_auth(&token).send()?)?.json()?;
    for a in page.value {
        println!(
            "{:>9}  {:28.28}  {:40.40}  {}",
            a.size.unwrap_or(0),
            a.content_type.unwrap_or_default(),
            a.name.unwrap_or_default(),
            a.id
        );
    }
    Ok(())
}

// Keep only the final path component of an attacker-named attachment, so a download cannot escape
// the output directory.
fn safe_name(name: Option<&str>, fallback: &str) -> String {
    name.and_then(|n| Path::new(n).file_name())
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

pub fn download(client: &Client, id: &str, attachment: Option<&str>, out: &Path) -> Result<()> {
    let token = graph_token(client)?;
    let url = format!(
        "{GRAPH}/me/messages/{}/attachments?$select=id,name,size,contentType",
        encode(id)
    );
    let page: AttachmentList = check(client.get(&url).bearer_auth(&token).send()?)?.json()?;
    fs::create_dir_all(out).with_context(|| format!("creating {}", out.display()))?;
    let mut any = false;
    for a in page.value {
        if let Some(want) = attachment {
            if want != a.id {
                continue;
            }
        }
        any = true;
        let bytes = check(
            client
                .get(format!(
                    "{GRAPH}/me/messages/{}/attachments/{}/$value",
                    encode(id),
                    encode(&a.id)
                ))
                .bearer_auth(&token)
                .send()?,
        )?
        .bytes()?;
        let path = out.join(safe_name(a.name.as_deref(), &a.id));
        fs::write(&path, &bytes).with_context(|| format!("writing {}", path.display()))?;
        println!("{}  ({} bytes)", path.display(), bytes.len());
    }
    if !any {
        bail!("no matching attachment on that message");
    }
    Ok(())
}

fn add_attachment(client: &Client, token: &str, msg_id: &str, path: &Path) -> Result<()> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("attachment path has no file name: {}", path.display()))?;
    if (bytes.len() as u64) < SMALL_ATTACH_LIMIT {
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
    if !session.upload_url.starts_with("https://") {
        bail!("refusing a non-https upload url");
    }
    let total = bytes.len();
    let mut start = 0;
    while start < total {
        let end = (start + UPLOAD_CHUNK).min(total);
        let chunk = bytes[start..end].to_vec();
        let resp = client
            .put(&session.upload_url)
            .header("Content-Length", chunk.len().to_string())
            .header("Content-Range", format!("bytes {}-{}/{}", start, end - 1, total))
            .body(chunk)
            .send()?;
        if !resp.status().is_success() {
            let status = resp.status();
            bail!("attachment upload failed {status}: {}", snippet(&resp.text().unwrap_or_default()));
        }
        start = end;
    }
    Ok(())
}
