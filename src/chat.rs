use anyhow::{anyhow, bail, Result};
use reqwest::blocking::Client;
use serde::Deserialize;

use crate::graph::{check, graph_token, GRAPH};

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
            Some(n) if n.starts_with("https://graph.microsoft.com/") => url = n,
            Some(_) => bail!("refusing a pagination link that is not on graph.microsoft.com"),
            None => return Ok(chats),
        }
    }
}

pub fn chats(client: &Client) -> Result<()> {
    let token = graph_token(client)?;
    for c in fetch_chats(client, &token)? {
        println!("{:9}  {:36.36}  {}", c.chat_type, c.label(), c.id);
    }
    Ok(())
}

pub fn send(client: &Client, chat: &str, message: &str) -> Result<()> {
    let token = graph_token(client)?;
    let id = resolve_chat(client, &token, chat)?;
    check(
        client
            .post(format!("{GRAPH}/chats/{id}/messages"))
            .bearer_auth(&token)
            .json(&serde_json::json!({ "body": { "content": message } }))
            .send()?,
    )?;
    println!("Sent.");
    Ok(())
}

// A Graph chat id is 19:...@... (@thread.v2 for groups, @unq.gbl.spaces for one-on-one); anything
// else is matched against chat labels.
fn resolve_chat(client: &Client, token: &str, needle: &str) -> Result<String> {
    if needle.trim().is_empty() {
        bail!("no chat name or id given");
    }
    if needle.starts_with("19:") && needle.contains('@') {
        return Ok(needle.to_string());
    }
    let mut hits = fetch_chats(client, token)?
        .into_iter()
        .filter(|c| c.label().to_lowercase().contains(&needle.to_lowercase()));
    let first = hits
        .next()
        .ok_or_else(|| anyhow!("no chat matches {needle:?}"))?;
    if hits.next().is_some() {
        bail!("{needle:?} matches more than one chat; use a longer name or the chat id from `natter chats`");
    }
    Ok(first.id)
}
