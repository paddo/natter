use anyhow::{anyhow, bail, Context, Result};
use reqwest::blocking::Client;
use serde::Deserialize;
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use crate::graph::{
    check, encode, graph_token, one_line, only_graph, plain_to_html, to_html, GRAPH,
};

// The folder the Teams client uploads chat attachments to; Teams lists the chat's files from it.
const CHAT_FILES: &str = "Microsoft Teams Chat Files";
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Deserialize)]
struct ChatPage {
    value: Vec<Chat>,
    #[serde(rename = "@odata.nextLink")]
    next: Option<String>,
}

#[derive(Deserialize)]
struct Chat {
    id: String,
    #[serde(rename = "chatType")]
    chat_type: String,
    topic: Option<String>,
    #[serde(default)]
    members: Vec<Member>,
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
        let members = sorted(self.members.iter().filter_map(|m| m.display_name.as_ref()).map(|n| n.to_lowercase()).collect());
        let wanted = sorted(needle_lower.split(',').map(|n| n.trim().to_string()).collect());
        members == wanted
    }

    fn label(&self) -> String {
        self.topic.clone().unwrap_or_else(|| {
            self.members
                .iter()
                .filter_map(|m| m.display_name.clone())
                .collect::<Vec<_>>()
                .join(", ")
        })
    }
}

fn fetch_chats(client: &Client, token: &str) -> Result<Vec<Chat>> {
    let mut url = format!("{GRAPH}/me/chats?$top=50&$expand=members");
    let mut chats = Vec::new();
    loop {
        let page: ChatPage = check(client.get(&url).bearer_auth(token).send()?)?.json()?;
        chats.extend(page.value);
        match page.next {
            Some(n) => url = only_graph(&n)?.to_string(),
            None => return Ok(chats),
        }
    }
}

pub fn chats(client: &Client) -> Result<()> {
    let token = graph_token(client)?;
    for c in fetch_chats(client, &token)? {
        println!("{:9}  {:36.36}  {}", c.chat_type, one_line(&c.label()), c.id);
    }
    Ok(())
}

#[derive(Deserialize)]
struct Uploaded {
    id: String,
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
}

#[derive(Deserialize)]
struct MemberPage {
    value: Vec<ChatMember>,
}

#[derive(Deserialize)]
struct ChatMember {
    #[serde(rename = "userId")]
    user_id: Option<String>,
    email: Option<String>,
}

#[derive(Deserialize)]
struct Claims {
    oid: String,
}

// The signed-in user's object id, read from the Graph access token. The token came straight from
// Entra over TLS, so its payload is trusted without verifying the signature.
fn my_id(token: &str) -> Result<String> {
    use base64::Engine;
    let payload = token
        .split('.')
        .nth(1)
        .ok_or_else(|| anyhow!("the access token is not a JWT"))?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload)?;
    Ok(serde_json::from_slice::<Claims>(&bytes)?.oid)
}

pub fn send(
    client: &Client,
    chat: &str,
    message: &str,
    attach: &[PathBuf],
    plain: bool,
) -> Result<()> {
    let token = graph_token(client)?;
    let id = resolve_chat(client, &token, chat)?;
    let payload = if attach.is_empty() {
        let body = if plain {
            serde_json::json!({ "contentType": "text", "content": message })
        } else {
            serde_json::json!({ "contentType": "html", "content": to_html(message) })
        };
        serde_json::json!({ "body": body })
    } else {
        let mut html = if plain {
            plain_to_html(message)
        } else {
            to_html(message)
        };
        // Read every file before uploading any, so a bad path cannot leave earlier files shared
        // with no message to point at them.
        let files = attach
            .iter()
            .map(|p| read_file(p))
            .collect::<Result<Vec<_>>>()?;
        let recipients = other_members(client, &token, &id)?;
        let mut attachments = Vec::new();
        for (name, bytes) in files {
            let item = upload(client, &token, &name, bytes)?;
            let att_id = attachment_id(&item.e_tag)
                .ok_or_else(|| anyhow!("unexpected eTag {:?} on {}", item.e_tag, item.name))?;
            share(client, &token, &item.id, &recipients)?;
            html.push_str(&format!("<attachment id=\"{att_id}\"></attachment>"));
            attachments.push(serde_json::json!({
                "id": att_id,
                "contentType": "reference",
                "contentUrl": item.web_dav_url,
                "name": item.name,
            }));
        }
        serde_json::json!({
            "body": { "contentType": "html", "content": html },
            "attachments": attachments,
        })
    };
    post(client, &token, &id, payload)
}

fn post(client: &Client, token: &str, chat_id: &str, payload: serde_json::Value) -> Result<()> {
    check(
        client
            .post(format!("{GRAPH}/chats/{}/messages", encode(chat_id)))
            .bearer_auth(token)
            .json(&payload)
            .send()?,
    )?;
    println!("Sent.");
    Ok(())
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

fn upload(client: &Client, token: &str, name: &str, bytes: Vec<u8>) -> Result<DriveItem> {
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
            .send()?,
    )?
    .json()?;
    // The upload response leaves out webDavUrl, so read the item back for it.
    Ok(check(
        client
            .get(format!(
                "{GRAPH}/me/drive/items/{}?$select=id,name,webDavUrl,eTag",
                encode(&uploaded.id)
            ))
            .bearer_auth(token)
            .send()?,
    )?
    .json()?)
}

// A member is named by email, or by object id when the chat holds no email for them (some guests).
fn other_members(client: &Client, token: &str, chat_id: &str) -> Result<Vec<serde_json::Value>> {
    let me = my_id(token)?;
    let page: MemberPage = check(
        client
            .get(format!("{GRAPH}/chats/{}/members", encode(chat_id)))
            .bearer_auth(token)
            .send()?,
    )?
    .json()?;
    page.value
        .into_iter()
        .filter(|m| m.user_id.as_deref() != Some(me.as_str()))
        .map(|m| match (m.email.filter(|e| !e.is_empty()), m.user_id) {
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
    check(
        client
            .post(format!("{GRAPH}/me/drive/items/{}/invite", encode(item_id)))
            .bearer_auth(token)
            .json(&serde_json::json!({
                "recipients": recipients,
                "requireSignIn": true,
                "sendInvitation": false,
                "roles": ["read"],
            }))
            .send()?,
    )?;
    Ok(())
}

// Teams identifies a reference attachment by the file's GUID, which the drive item carries in its
// eTag as "{GUID},version".
fn attachment_id(e_tag: &str) -> Option<String> {
    let guid = e_tag
        .trim_matches('"')
        .split(',')
        .next()?
        .trim_matches(|c| c == '{' || c == '}');
    (guid.len() == 36).then(|| guid.to_string())
}

// A Graph chat id is 19:...@... (@thread.v2 for groups, @unq.gbl.spaces for one-on-one); anything
// else is matched against chat labels.
pub fn resolve_chat(client: &Client, token: &str, needle: &str) -> Result<String> {
    if needle.trim().is_empty() {
        bail!("no chat name or id given");
    }
    if needle.starts_with("19:") && needle.contains('@') {
        return Ok(needle.to_string());
    }
    pick_chat(fetch_chats(client, token)?, needle)
}

// A name that is exactly one chat's label picks it, even when it is also part of other labels.
// Graph lists a chat's members in no fixed order, so a chat with no topic also matches its member
// names in any order.
fn pick_chat(chats: Vec<Chat>, needle: &str) -> Result<String> {
    let needle_lower = needle.to_lowercase();
    let hits: Vec<Chat> = chats
        .into_iter()
        .filter(|c| c.label().to_lowercase().contains(&needle_lower) || c.is_named(&needle_lower))
        .collect();
    let exact: Vec<&Chat> = hits.iter().filter(|c| c.is_named(&needle_lower)).collect();
    match (hits.len(), exact.as_slice()) {
        (0, _) => bail!("no chat matches {needle:?}"),
        (1, _) => Ok(hits[0].id.clone()),
        (_, [one]) => Ok(one.id.clone()),
        _ => bail!("{needle:?} matches more than one chat; use a longer name or the chat id from `natter chats`"),
    }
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

    #[test]
    fn my_id_reads_oid_claim() {
        use base64::Engine;
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"oid":"abc-123"}"#);
        assert_eq!(my_id(&format!("h.{payload}.s")).unwrap(), "abc-123");
    }

    fn chat(id: &str, topic: &str) -> Chat {
        Chat { id: id.into(), chat_type: "group".into(), topic: Some(topic.into()), members: vec![] }
    }

    #[test]
    fn pick_chat_prefers_an_exact_label() {
        let chats = vec![chat("a", "Stand-Up"), chat("b", "Friday Stand-Up"), chat("c", "Release")];
        assert_eq!(pick_chat(chats, "stand-up").unwrap(), "a");
    }

    #[test]
    fn pick_chat_matches_member_names_in_any_order() {
        let one = |names: &[&str]| Chat {
            id: names.join("+"),
            chat_type: "oneOnOne".into(),
            topic: None,
            members: names.iter().map(|n| Member { display_name: Some((*n).into()) }).collect(),
        };
        let chats = vec![one(&["Ada Lovelace", "Grace Hopper"]), one(&["Grace Hopper", "Ada Lovelace", "Alan Turing"])];
        assert_eq!(pick_chat(chats, "Grace Hopper, Ada Lovelace").unwrap(), "Ada Lovelace+Grace Hopper");
    }

    #[test]
    fn pick_chat_refuses_ambiguous_and_missing() {
        let chats = || vec![chat("a", "Stand-Up Mon"), chat("b", "Stand-Up Fri")];
        assert!(pick_chat(chats(), "stand-up").is_err());
        assert!(pick_chat(chats(), "nothing").is_err());
        assert_eq!(pick_chat(chats(), "fri").unwrap(), "b");
    }

    #[test]
    fn attachment_id_rejects_other_shapes() {
        assert_eq!(attachment_id("\"abc,1\""), None);
        assert_eq!(attachment_id(""), None);
    }
}
