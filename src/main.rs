mod calendar;
mod chat;
mod graph;
mod mail;
mod messages;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use reqwest::blocking::Client;
use std::{path::PathBuf, time::Duration};

#[derive(Parser)]
#[command(about = "Microsoft Teams chats and Outlook mail from the command line, as yourself")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Sign in once with the device-code flow; stores the refresh token in ~/.config/natter/refresh_token
    Login,
    /// List your chats with their ids
    Chats,
    /// Send a message to a chat, named by a case-insensitive substring or a chat id
    Send {
        chat: String,
        message: String,
        /// upload a file to your OneDrive, share it with the chat and attach it; repeat for more
        #[arg(long = "attach")]
        attach: Vec<PathBuf>,
        /// send as plain text instead of rendering Markdown
        #[arg(long)]
        plain: bool,
    },
    /// Show a chat's recent messages, oldest first, with each message's id
    Read {
        chat: String,
        #[arg(short = 'n', long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..))]
        count: u32,
    },
    /// Download the files and images of one chat message, by the id `read` shows
    Download {
        chat: String,
        message: String,
        #[arg(long, default_value = ".")]
        out: PathBuf,
    },
    /// Outlook mail
    Mail {
        #[command(subcommand)]
        cmd: MailCmd,
    },
    /// Outlook calendar
    Cal {
        #[command(subcommand)]
        cmd: CalCmd,
    },
}

#[derive(Subcommand)]
enum CalCmd {
    /// List upcoming events
    List {
        #[arg(long, default_value_t = 7, value_parser = clap::value_parser!(u32).range(1..))]
        days: u32,
    },
    /// Create an event and invite attendees
    Create {
        #[arg(long)]
        subject: String,
        /// local start, e.g. 2026-12-05T14:00:00
        #[arg(long)]
        start: String,
        /// local end, e.g. 2026-12-05T14:30:00
        #[arg(long)]
        end: String,
        /// invite an attendee by email; repeat for more
        #[arg(long = "attendee")]
        attendee: Vec<String>,
        /// make it a Teams online meeting with a join link
        #[arg(long)]
        online: bool,
        #[arg(long)]
        location: Option<String>,
        #[arg(long)]
        body: Option<String>,
        /// Windows or IANA time zone; defaults to the machine's time zone
        #[arg(long)]
        tz: Option<String>,
        /// treat the body as plain text instead of Markdown
        #[arg(long)]
        plain: bool,
    },
}

#[derive(Subcommand)]
enum MailCmd {
    /// List messages in a folder
    List {
        #[arg(long, default_value = "inbox")]
        folder: String,
        #[arg(short = 'n', long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..))]
        count: u32,
    },
    /// Show a message by id
    Read { id: String },
    /// Compose and send a message
    Send {
        #[arg(long = "to", required = true)]
        to: Vec<String>,
        #[arg(long = "cc")]
        cc: Vec<String>,
        #[arg(long = "bcc")]
        bcc: Vec<String>,
        #[arg(long)]
        subject: String,
        #[arg(long)]
        body: String,
        #[arg(long = "attach")]
        attach: Vec<PathBuf>,
        /// send as plain text instead of rendering Markdown
        #[arg(long)]
        plain: bool,
    },
    /// Reply to a message; --all for reply-all
    Reply {
        id: String,
        #[arg(long)]
        body: String,
        #[arg(long)]
        all: bool,
        #[arg(long = "attach")]
        attach: Vec<PathBuf>,
        /// send as plain text instead of rendering Markdown
        #[arg(long)]
        plain: bool,
    },
    /// List a message's attachments with their ids
    Attachments { id: String },
    /// Download attachments from a message
    Download {
        id: String,
        /// a single attachment id; omit to download them all
        #[arg(long)]
        attachment: Option<String>,
        #[arg(long, default_value = ".")]
        out: PathBuf,
    },
}

fn main() -> Result<()> {
    let cmd = Cli::parse().cmd;
    let client = Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("building HTTP client")?;
    match cmd {
        Cmd::Login => graph::login(&client),
        Cmd::Chats => chat::chats(&client),
        Cmd::Send { chat, message, attach, plain } => chat::send(&client, &chat, &message, &attach, plain),
        Cmd::Read { chat, count } => messages::read(&client, &chat, count),
        Cmd::Download { chat, message, out } => messages::download(&client, &chat, &message, &out),
        Cmd::Mail { cmd } => match cmd {
            MailCmd::List { folder, count } => mail::list(&client, &folder, count),
            MailCmd::Read { id } => mail::read(&client, &id),
            MailCmd::Send { to, cc, bcc, subject, body, attach, plain } => {
                mail::send(&client, &to, &cc, &bcc, &subject, &body, &attach, plain)
            }
            MailCmd::Reply { id, body, all, attach, plain } => {
                mail::reply(&client, &id, &body, all, &attach, plain)
            }
            MailCmd::Attachments { id } => mail::attachments(&client, &id),
            MailCmd::Download { id, attachment, out } => {
                mail::download(&client, &id, attachment.as_deref(), &out)
            }
        },
        Cmd::Cal { cmd } => match cmd {
            CalCmd::List { days } => calendar::list(&client, days),
            CalCmd::Create {
                subject,
                start,
                end,
                attendee,
                online,
                location,
                body,
                tz,
                plain,
            } => calendar::create(
                &client,
                &subject,
                &start,
                &end,
                &attendee,
                online,
                location.as_deref(),
                body.as_deref(),
                plain,
                tz.as_deref(),
            ),
        },
    }
}
