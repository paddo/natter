use anyhow::{anyhow, bail, Context, Result};
use reqwest::blocking::Client;
use serde::Deserialize;
use std::{
    collections::HashSet,
    fs,
    ops::ControlFlow,
    path::{Path, PathBuf},
    time::Duration,
};

use crate::graph::{
    check, encode, failure, graph_token, one_line, pages, plain_to_html, snippet, to_html,
    SendGraph, GRAPH,
};

// The folder the Teams client uploads chat attachments to; Teams lists the chat's files from it.
const CHAT_FILES: &str = "Microsoft Teams Chat Files";
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(300);
// A single PUT uploads a drive file up to 250 MB; a larger file needs an upload session.
const SIMPLE_UPLOAD_MAX: usize = 250_000_000;
// Upload-session fragments must be a multiple of 320 KiB; 5 MiB is 16 of them.
const DRIVE_CHUNK: usize = 5 * 1024 * 1024;
const UNNAMED: &str = "(unknown)";

#[derive(Deserialize)]
pub(crate) struct Chat {
    pub(crate) id: String,
    #[serde(rename = "chatType")]
    chat_type: String,
    topic: Option<String>,
    #[serde(default)]
    members: Vec<Member>,
    viewpoint: Option<Viewpoint>,
    #[serde(rename = "lastMessagePreview")]
    last_message: Option<LastMessage>,
}

#[derive(Deserialize)]
struct Viewpoint {
    #[serde(rename = "lastMessageReadDateTime")]
    last_read: Option<String>,
}

#[derive(Deserialize)]
struct LastMessage {
    #[serde(rename = "createdDateTime")]
    created: Option<String>,
}

// Graph drops trailing zeros from the fraction, so "38.99Z" and "38.990Z" are the same instant.
pub(crate) fn instant(utc: &str) -> (&str, String) {
    let utc = utc.trim_end_matches('Z');
    let (seconds, fraction) = utc.split_once('.').unwrap_or((utc, ""));
    (seconds, format!("{fraction:0<9}"))
}

#[derive(Deserialize)]
struct Member {
    #[serde(rename = "displayName")]
    display_name: Option<String>,
}

impl Chat {
    fn is_named(&self, needle_lower: &str) -> bool {
        if self.label().to_lowercase() == needle_lower {
            return true;
        }
        if self.topic.is_some() {
            return false;
        }
        let sorted = |names: Vec<String>| {
            let mut names = names;
            names.sort();
            names
        };
        // A member with no display name joins as UNNAMED, so an incomplete member list cannot match
        // a name exactly and hide a recipient.
        let members = sorted(
            self.members
                .iter()
                .map(|m| m.display_name.clone().unwrap_or_else(|| UNNAMED.into()).to_lowercase())
                .collect(),
        );
        let wanted = sorted(needle_lower.split(',').map(|n| n.trim().to_string()).collect());
        members == wanted
    }

    // Sending a message moves the read time to that message, so the user's own last message is read.
    pub(crate) fn is_unread(&self) -> bool {
        let Some(created) = self.last_message.as_ref().and_then(|m| m.created.as_deref()) else {
            return false;
        };
        match self.last_read() {
            Some(read) => instant(created) > instant(read),
            None => true,
        }
    }

    pub(crate) fn last_read(&self) -> Option<&str> {
        self.viewpoint.as_ref().and_then(|v| v.last_read.as_deref())
    }

    pub(crate) fn line(&self) -> String {
        let unread = if self.is_unread() { '*' } else { ' ' };
        format!("{unread} {:9}  {:36.36}  {}", self.chat_type, one_line(&self.label()), self.id)
    }

    fn label(&self) -> String {
        self.topic.clone().unwrap_or_else(|| {
            self.members
                .iter()
                .map(|m| m.display_name.clone().unwrap_or_else(|| UNNAMED.into()))
                .collect::<Vec<_>>()
                .join(", ")
        })
    }
}

pub(crate) fn fetch_chats(client: &Client, token: &str) -> Result<Vec<Chat>> {
    let url = format!("{GRAPH}/me/chats?$top=50&$expand=members,lastMessagePreview");
    let mut chats = Vec::new();
    pages(client, token, url, None, |page: Vec<Chat>| {
        chats.extend(page);
        ControlFlow::Continue(())
    })?;
    // Graph paging can return a chat on more than one page; keep the first of each id.
    let mut seen = HashSet::new();
    chats.retain(|c| seen.insert(c.id.clone()));
    Ok(chats)
}

pub fn chats(client: &Client) -> Result<()> {
    let token = graph_token(client)?;
    for c in fetch_chats(client, &token)? {
        println!("{}", c.line());
    }
    Ok(())
}

#[derive(Deserialize)]
struct Uploaded {
    id: String,
}

#[derive(Deserialize)]
struct UploadSession {
    #[serde(rename = "uploadUrl")]
    upload_url: String,
}

#[derive(Deserialize)]
struct InviteResponse {
    #[serde(default)]
    value: Vec<InvitePermission>,
}

#[derive(Deserialize)]
struct InvitePermission {
    error: Option<InviteError>,
}

#[derive(Deserialize)]
struct InviteError {
    message: Option<String>,
}

#[derive(Deserialize)]
struct DriveItem {
    id: String,
    name: String,
    // The file's path URL; webUrl can be an Office viewer link, which Teams cannot open as a file.
    #[serde(rename = "webDavUrl")]
    web_dav_url: String,
    #[serde(rename = "eTag")]
    e_tag: String,
    #[serde(rename = "createdBy")]
    created_by: CreatedBy,
}

#[derive(Deserialize)]
struct CreatedBy {
    user: Owner,
}

#[derive(Deserialize)]
struct Owner {
    id: String,
}

#[derive(Deserialize)]
struct ChatMember {
    #[serde(rename = "userId")]
    user_id: Option<String>,
    email: Option<String>,
}

pub fn send(
    client: &Client,
    chat: &str,
    message: &str,
    attach: &[PathBuf],
    plain: bool,
) -> Result<()> {
    let token = graph_token(client)?;
    let (id, label) = resolve_chat_labelled(client, &token, chat)?;
    // Teams drops the line breaks of a text body, so a plain message goes as HTML too.
    let mut html = if plain {
        plain_to_html(message)
    } else {
        to_html(message)
    };
    if attach.is_empty() {
        let body = serde_json::json!({ "contentType": "html", "content": html });
        return post(client, &token, &id, label.as_deref(), serde_json::json!({ "body": body }), &[]);
    }
    // Read every file before uploading any, so a bad path fails before anything is shared.
    let files = attach
        .iter()
        .map(|p| read_file(p))
        .collect::<Result<Vec<_>>>()?;
    let members = chat_members(client, &token, &id)?;
    let mut uploaded = Vec::new();
    let mut attachments = Vec::new();
    // Any failure here means no message is posted, so remove the files already uploaded.
    let built = (|| -> Result<()> {
        for (name, bytes) in files {
            let item_id = put_file(client, &token, &name, bytes)?;
            uploaded.push((item_id.clone(), name.clone()));
            let item = get_item(client, &token, &item_id)?;
            let att_id = attachment_id(&item.e_tag)
                .ok_or_else(|| anyhow!("unexpected eTag {:?} on {}", item.e_tag, item.name))?;
            let recipients = other_members(&members, &item.created_by.user.id)?;
            share(client, &token, &item.id, &recipients)?;
            html.push_str(&format!("<attachment id=\"{att_id}\"></attachment>"));
            attachments.push(serde_json::json!({
                "id": att_id,
                "contentType": "reference",
                "contentUrl": item.web_dav_url,
                "name": item.name,
            }));
        }
        Ok(())
    })();
    if let Err(e) = built {
        return Err(with_remaining(e, remove_uploaded(client, &token, &uploaded)));
    }
    let payload = serde_json::json!({
        "body": { "contentType": "html", "content": html },
        "attachments": attachments,
    });
    post(client, &token, &id, label.as_deref(), payload, &uploaded)
}

// On a definite rejection (a 4xx) the uploaded files are removed, since no message points at them.
// On a 5xx or a transport error the send outcome is unknown, so the files are kept and named.
fn post(
    client: &Client,
    token: &str,
    chat_id: &str,
    target: Option<&str>,
    payload: serde_json::Value,
    uploaded: &[(String, String)],
) -> Result<()> {
    let sent = client
        .post(format!("{GRAPH}/chats/{}/messages", encode(chat_id)))
        .bearer_auth(token)
        .json(&payload)
        .send_graph();
    match sent {
        Ok(resp) if resp.status().is_success() => {
            match target {
                Some(t) => println!("Sent to {t}."),
                None => println!("Sent."),
            }
            Ok(())
        }
        Ok(resp) => {
            let status = resp.status();
            let e = failure(resp);
            if status.is_client_error() {
                Err(with_remaining(e, remove_uploaded(client, token, uploaded)))
            } else {
                Err(kept(e, uploaded))
            }
        }
        Err(err) => Err(kept(
            anyhow!("posting the message failed: {}", one_line(&err.without_url().to_string())),
            uploaded,
        )),
    }
}

fn remove_uploaded(client: &Client, token: &str, items: &[(String, String)]) -> Vec<String> {
    items
        .iter()
        .filter(|(id, _)| delete_item(client, token, id).is_err())
        .map(|(_, name)| name.clone())
        .collect()
}

fn delete_item(client: &Client, token: &str, id: &str) -> Result<()> {
    check(
        client
            .delete(format!("{GRAPH}/me/drive/items/{}", encode(id)))
            .bearer_auth(token)
            .send_graph()?,
    )?;
    Ok(())
}

fn with_remaining(e: anyhow::Error, remaining: Vec<String>) -> anyhow::Error {
    if remaining.is_empty() {
        e
    } else {
        anyhow!(
            "{e}\nthese uploaded file(s) could not be removed from your OneDrive '{CHAT_FILES}' folder; delete them there: {}",
            remaining.join(", ")
        )
    }
}

fn kept(e: anyhow::Error, items: &[(String, String)]) -> anyhow::Error {
    if items.is_empty() {
        e
    } else {
        let names: Vec<&str> = items.iter().map(|(_, n)| n.as_str()).collect();
        anyhow!("{e}\nthese uploaded file(s) were kept in your OneDrive '{CHAT_FILES}' folder because the send outcome is unknown: {}", names.join(", "))
    }
}

// Uploads keep their name; a clash in the folder gets a numbered name rather than overwriting an
// earlier attachment that another chat may still link to.
fn read_file(path: &Path) -> Result<(String, Vec<u8>)> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("{} has no usable file name", path.display()))?;
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Ok((name.to_string(), bytes))
}

fn put_file(client: &Client, token: &str, name: &str, bytes: Vec<u8>) -> Result<String> {
    if bytes.len() <= SIMPLE_UPLOAD_MAX {
        let url = format!(
            "{GRAPH}/me/drive/root:/{}/{}:/content?@microsoft.graph.conflictBehavior=rename",
            encode(CHAT_FILES),
            encode(name)
        );
        let uploaded: Uploaded = check(
            client
                .put(url)
                .bearer_auth(token)
                .timeout(UPLOAD_TIMEOUT)
                .body(bytes)
                .send_graph()?,
        )?
        .json()?;
        Ok(uploaded.id)
    } else {
        upload_session(client, token, name, &bytes)
    }
}

// The upload session takes the file in fragments; the final fragment's response carries the created
// drive item. The session URL authorises on its own, so no bearer is attached.
fn upload_session(client: &Client, token: &str, name: &str, bytes: &[u8]) -> Result<String> {
    let session: UploadSession = check(
        client
            .post(format!(
                "{GRAPH}/me/drive/root:/{}/{}:/createUploadSession",
                encode(CHAT_FILES),
                encode(name)
            ))
            .bearer_auth(token)
            .json(&serde_json::json!({
                "item": { "@microsoft.graph.conflictBehavior": "rename" }
            }))
            .send_graph()?,
    )?
    .json()?;
    if !session.upload_url.starts_with("https://") {
        bail!("refusing a non-https upload url");
    }
    let total = bytes.len();
    let mut start = 0;
    loop {
        let end = (start + DRIVE_CHUNK).min(total);
        let resp = client
            .put(&session.upload_url)
            .timeout(UPLOAD_TIMEOUT)
            .header("Content-Range", format!("bytes {}-{}/{}", start, end - 1, total))
            .body(bytes[start..end].to_vec())
            .send_graph()
            .map_err(reqwest::Error::without_url)?;
        if !resp.status().is_success() {
            bail!(
                "the attachment upload failed {}: {}",
                resp.status(),
                one_line(&snippet(&resp.text().unwrap_or_default()))
            );
        }
        start = end;
        if start >= total {
            let item: Uploaded = resp.json()?;
            return Ok(item.id);
        }
    }
}

// The upload response leaves out webDavUrl, so read the item back for it, its eTag and its owner.
fn get_item(client: &Client, token: &str, id: &str) -> Result<DriveItem> {
    Ok(check(
        client
            .get(format!(
                "{GRAPH}/me/drive/items/{}?$select=id,name,webDavUrl,eTag,createdBy",
                encode(id)
            ))
            .bearer_auth(token)
            .send_graph()?,
    )?
    .json()?)
}

fn chat_members(client: &Client, token: &str, chat_id: &str) -> Result<Vec<ChatMember>> {
    let url = format!("{GRAPH}/chats/{}/members", encode(chat_id));
    let mut members = Vec::new();
    pages(client, token, url, None, |page: Vec<ChatMember>| {
        members.extend(page);
        ControlFlow::Continue(())
    })?;
    Ok(members)
}

// Everyone but the sender, who is the uploaded file's owner. MUST NOT ask Graph for /me here: Entra
// rate limits it per app and tenant, and natter shares the Office app id.
// A member is named by email, or by object id when the chat holds no email for them (some guests).
fn other_members(members: &[ChatMember], me: &str) -> Result<Vec<serde_json::Value>> {
    members
        .iter()
        .filter(|m| !m.user_id.as_deref().is_some_and(|id| id.eq_ignore_ascii_case(me)))
        .map(|m| match (m.email.as_deref().filter(|e| !e.is_empty()), &m.user_id) {
            (Some(email), _) => Ok(serde_json::json!({ "email": email })),
            (None, Some(object_id)) => Ok(serde_json::json!({ "objectId": object_id })),
            (None, None) => bail!("a chat member has neither an email nor a user id to share with"),
        })
        .collect()
}

// Read-only, sign-in required and no invitation mail: the chat message is the notification.
fn share(client: &Client, token: &str, item_id: &str, recipients: &[serde_json::Value]) -> Result<()> {
    if recipients.is_empty() {
        return Ok(());
    }
    // Graph can grant some recipients and fail others, returning 207 with a per-recipient error.
    let resp: InviteResponse = check(
        client
            .post(format!("{GRAPH}/me/drive/items/{}/invite", encode(item_id)))
            .bearer_auth(token)
            .json(&serde_json::json!({
                "recipients": recipients,
                "requireSignIn": true,
                "sendInvitation": false,
                "roles": ["read"],
            }))
            .send_graph()?,
    )?
    .json()?;
    let errors = invite_errors(&resp);
    if !errors.is_empty() {
        bail!(
            "sharing the file failed for {} recipient(s): {}",
            errors.len(),
            errors.join("; ")
        );
    }
    Ok(())
}

fn invite_errors(resp: &InviteResponse) -> Vec<String> {
    resp.value
        .iter()
        .filter_map(|p| p.error.as_ref())
        .map(|e| e.message.clone().unwrap_or_else(|| "unknown error".into()))
        .collect()
}

// Teams identifies a reference attachment by the file's GUID, which the drive item carries in its
// eTag as "{GUID},version".
fn attachment_id(e_tag: &str) -> Option<String> {
    let guid = e_tag
        .trim_matches('"')
        .split(',')
        .next()?
        .trim_matches(|c| c == '{' || c == '}');
    is_guid(guid).then(|| guid.to_string())
}

fn is_guid(s: &str) -> bool {
    s.len() == 36
        && s.char_indices().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

// A Graph chat id is 19:...@... (@thread.v2 for groups, @unq.gbl.spaces for one-on-one); anything
// else is matched against chat labels.
pub fn resolve_chat(client: &Client, token: &str, needle: &str) -> Result<String> {
    Ok(resolve_chat_labelled(client, token, needle)?.0)
}

// The chat id, plus its label when a name (not an id) selected it, so send can show the target.
pub(crate) fn resolve_chat_labelled(
    client: &Client,
    token: &str,
    needle: &str,
) -> Result<(String, Option<String>)> {
    if needle.trim().is_empty() {
        bail!("no chat name or id given");
    }
    if needle.starts_with("19:") && needle.contains('@') {
        return Ok((needle.to_string(), None));
    }
    let (id, label) = pick_chat(fetch_chats(client, token)?, needle)?;
    Ok((id, Some(label)))
}

// A name that is exactly one chat's label picks it, even when it is also part of other labels.
// Graph lists a chat's members in no fixed order, so a chat with no topic also matches its member
// names in any order.
fn pick_chat(chats: Vec<Chat>, needle: &str) -> Result<(String, String)> {
    let needle_lower = needle.to_lowercase();
    let hits: Vec<Chat> = chats
        .into_iter()
        .filter(|c| c.label().to_lowercase().contains(&needle_lower) || c.is_named(&needle_lower))
        .collect();
    let exact: Vec<&Chat> = hits.iter().filter(|c| c.is_named(&needle_lower)).collect();
    let chosen = match (hits.len(), exact.as_slice()) {
        (0, _) => bail!("no chat matches {needle:?}"),
        (1, _) => &hits[0],
        (_, [one]) => one,
        _ => bail!("{needle:?} matches more than one chat; use a longer name or the chat id from `natter chats`"),
    };
    Ok((chosen.id.clone(), one_line(&chosen.label())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachment_id_reads_guid_from_etag() {
        assert_eq!(
            attachment_id("\"{0F4D2C1A-1B2C-4D5E-8F90-A1B2C3D4E5F6},2\"").as_deref(),
            Some("0F4D2C1A-1B2C-4D5E-8F90-A1B2C3D4E5F6")
        );
    }

    fn chat(id: &str, topic: &str) -> Chat {
        Chat { id: id.into(), chat_type: "group".into(), topic: Some(topic.into()), members: vec![], viewpoint: None, last_message: None }
    }

    #[test]
    fn pick_chat_prefers_an_exact_label() {
        let chats = vec![chat("a", "Stand-Up"), chat("b", "Friday Stand-Up"), chat("c", "Release")];
        assert_eq!(pick_chat(chats, "stand-up").unwrap().0, "a");
    }

    #[test]
    fn pick_chat_matches_member_names_in_any_order() {
        let one = |names: &[&str]| Chat {
            id: names.join("+"),
            chat_type: "oneOnOne".into(),
            topic: None,
            members: names.iter().map(|n| Member { display_name: Some((*n).into()) }).collect(),
            viewpoint: None,
            last_message: None,
        };
        let chats = vec![one(&["Ada Lovelace", "Grace Hopper"]), one(&["Grace Hopper", "Ada Lovelace", "Alan Turing"])];
        assert_eq!(pick_chat(chats, "Grace Hopper, Ada Lovelace").unwrap().0, "Ada Lovelace+Grace Hopper");
    }

    #[test]
    fn pick_chat_refuses_ambiguous_and_missing() {
        let chats = || vec![chat("a", "Stand-Up Mon"), chat("b", "Stand-Up Fri")];
        assert!(pick_chat(chats(), "stand-up").is_err());
        assert!(pick_chat(chats(), "nothing").is_err());
        assert_eq!(pick_chat(chats(), "fri").unwrap().0, "b");
    }

    #[test]
    fn attachment_id_rejects_other_shapes() {
        assert_eq!(attachment_id("\"abc,1\""), None);
        assert_eq!(attachment_id(""), None);
    }

    #[test]
    fn is_guid_rejects_non_hex() {
        assert!(!is_guid(&"z".repeat(36)));
        assert!(is_guid("0F4D2C1A-1B2C-4D5E-8F90-A1B2C3D4E5F6"));
    }

    #[test]
    fn unnamed_member_blocks_an_exact_match() {
        let chat = Chat {
            id: "x".into(),
            chat_type: "group".into(),
            topic: None,
            members: vec![
                Member { display_name: Some("Ada Lovelace".into()) },
                Member { display_name: None },
            ],
            viewpoint: None,
            last_message: None,
        };
        assert!(!chat.is_named("ada lovelace"));
    }

    #[test]
    fn is_unread_compares_the_last_message_with_the_read_time() {
        let state = |read: Option<&str>, created: Option<&str>| Chat {
            viewpoint: Some(Viewpoint { last_read: read.map(Into::into) }),
            last_message: created.map(|c| LastMessage { created: Some(c.into()) }),
            ..chat("a", "Release")
        };
        assert!(state(Some("2026-12-08T00:28:38.99Z"), Some("2026-12-08T04:42:16.269Z")).is_unread());
        assert!(!state(Some("2026-12-08T04:42:21.065Z"), Some("2026-12-08T04:42:21.065Z")).is_unread());
        assert!(!state(Some("2026-12-08T04:42:21.5Z"), Some("2026-12-08T04:42:21.065Z")).is_unread());
        assert!(state(Some("2026-12-08T04:42:21Z"), Some("2026-12-08T04:42:21.065Z")).is_unread());
        assert!(!state(Some("2026-12-08T04:42:21.99Z"), Some("2026-12-08T04:42:21.990Z")).is_unread());
        assert!(state(None, Some("2026-12-08T04:42:21.065Z")).is_unread());
        assert!(!state(Some("2026-12-08T04:42:21.065Z"), None).is_unread());
        assert!(!chat("a", "Release").is_unread());
    }

    #[test]
    fn other_members_leaves_out_the_sender() {
        let members: Vec<ChatMember> = serde_json::from_str(
            r#"[{"userId":"ME","email":"me@x.com"},{"userId":"a","email":"a@x.com"},{"userId":"g","email":""}]"#,
        )
        .unwrap();
        assert_eq!(
            other_members(&members, "me").unwrap(),
            vec![serde_json::json!({ "email": "a@x.com" }), serde_json::json!({ "objectId": "g" })]
        );
    }

    #[test]
    fn invite_errors_collects_failed_recipients() {
        let resp: InviteResponse = serde_json::from_str(
            r#"{"value":[{"roles":["read"]},{"error":{"code":"notAllowed","message":"blocked"}}]}"#,
        )
        .unwrap();
        assert_eq!(invite_errors(&resp), vec!["blocked".to_string()]);
    }
}
