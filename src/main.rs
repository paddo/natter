use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use serde::Deserialize;
use std::{thread, time::Duration};

const TEAMS_CLIENT: &str = "1fec8e78-bce4-4aaf-ab1b-5451cc387264";
const OFFICE_CLIENT: &str = "d3590ed6-52b3-4102-aeff-aad2292ab01c";
const AUTHORITY: &str = "https://login.microsoftonline.com/organizations/oauth2/v2.0";
const NATIVE_SCOPE: &str = "offline_access openid profile https://api.spaces.skype.com/.default";
const GRAPH_SCOPE: &str = "https://graph.microsoft.com/Chat.ReadWrite offline_access";
const GRAPH: &str = "https://graph.microsoft.com/v1.0";
const KEYRING_SERVICE: &str = "natter";
const KEYRING_USER: &str = "refresh_token";

#[derive(Parser)]
#[command(about = "Post and read Microsoft Teams chats from the command line, as yourself")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Sign in once with the device-code flow; stores the refresh token in the keychain
    Login,
    /// List your recent chats
    Chats,
    /// Send a message to a chat, named by a case-insensitive substring or a chat id
    Send { chat: String, message: String },
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Login => login(),
        Cmd::Chats => chats(),
        Cmd::Send { chat, message } => send(&chat, &message),
    }
}

#[derive(Deserialize)]
struct DeviceCode {
    device_code: String,
    interval: u64,
    message: String,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

fn http() -> reqwest::blocking::Client {
    reqwest::blocking::Client::new()
}

fn keyring() -> Result<keyring::Entry> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER).context("keychain entry")
}

// Device-code against the Teams client asks only for a Teams-native scope, which the tenant has
// already consented, so no admin approval is prompted. The refresh token it returns is a FOCI
// family token; graph_token() redeems it for a Graph audience.
fn login() -> Result<()> {
    let client = http();
    let dc: DeviceCode = client
        .post(format!("{AUTHORITY}/devicecode"))
        .form(&[("client_id", TEAMS_CLIENT), ("scope", NATIVE_SCOPE)])
        .send()?
        .error_for_status()?
        .json()?;
    println!("{}", dc.message);
    loop {
        thread::sleep(Duration::from_secs(dc.interval));
        let tr: TokenResponse = client
            .post(format!("{AUTHORITY}/token"))
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("client_id", TEAMS_CLIENT),
                ("device_code", &dc.device_code),
            ])
            .send()?
            .json()?;
        if let Some(rt) = tr.refresh_token {
            keyring()?.set_password(&rt)?;
            println!("Signed in.");
            return Ok(());
        }
        match tr.error.as_deref() {
            Some("authorization_pending") | Some("slow_down") => continue,
            Some(e) => bail!("{e}: {}", tr.error_description.unwrap_or_default()),
            None => bail!("no token and no error in the response"),
        }
    }
}

// Redeem the stored FOCI refresh token against the Office client for a Graph token. Each redeem
// rotates the refresh token, so persist the new one.
fn graph_token() -> Result<String> {
    let entry = keyring()?;
    let rt = entry
        .get_password()
        .map_err(|_| anyhow!("not signed in; run `natter login`"))?;
    let tr: TokenResponse = http()
        .post(format!("{AUTHORITY}/token"))
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", OFFICE_CLIENT),
            ("refresh_token", &rt),
            ("scope", GRAPH_SCOPE),
        ])
        .send()?
        .json()?;
    if let Some(e) = tr.error {
        bail!("{e}: {}", tr.error_description.unwrap_or_default());
    }
    if let Some(new_rt) = tr.refresh_token {
        entry.set_password(&new_rt)?;
    }
    tr.access_token.ok_or_else(|| anyhow!("no access token in the response"))
}

#[derive(Deserialize)]
struct ChatList {
    value: Vec<Chat>,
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

fn fetch_chats(token: &str) -> Result<Vec<Chat>> {
    let list: ChatList = http()
        .get(format!("{GRAPH}/me/chats?$top=50&$expand=members"))
        .bearer_auth(token)
        .send()?
        .error_for_status()?
        .json()?;
    Ok(list.value)
}

fn chats() -> Result<()> {
    let token = graph_token()?;
    for c in fetch_chats(&token)? {
        println!("{:10}  {}", c.chat_type, c.label());
    }
    Ok(())
}

fn send(chat: &str, message: &str) -> Result<()> {
    let token = graph_token()?;
    let id = resolve_chat(&token, chat)?;
    http()
        .post(format!("{GRAPH}/chats/{id}/messages"))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "body": { "content": message } }))
        .send()?
        .error_for_status()?;
    println!("Sent.");
    Ok(())
}

// A Graph chat id carries a colon (19:...@thread.v2); anything else is matched against chat labels.
fn resolve_chat(token: &str, needle: &str) -> Result<String> {
    if needle.contains(':') {
        return Ok(needle.to_string());
    }
    let mut hits = fetch_chats(token)?
        .into_iter()
        .filter(|c| c.label().to_lowercase().contains(&needle.to_lowercase()));
    let first = hits.next().ok_or_else(|| anyhow!("no chat matches {needle:?}"))?;
    if hits.next().is_some() {
        bail!("{needle:?} matches more than one chat; use a longer name or the chat id");
    }
    Ok(first.id)
}
