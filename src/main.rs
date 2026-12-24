mod calendar;
mod chat;
mod contacts;
mod graph;
mod mail;
mod messages;
mod schedule;
mod tasks;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use reqwest::blocking::Client;
use std::{path::PathBuf, time::Duration};

#[derive(Parser)]
#[command(about = "Microsoft Teams and Outlook (mail, calendar, contacts, tasks) from the command line, as yourself")]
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
        /// send later, at this local time, e.g. 2026-12-05T14:00 (macOS only)
        #[arg(long)]
        at: Option<String>,
    },
    /// List the messages `send --at` holds, and any that failed
    Scheduled,
    /// Remove a scheduled message by the id `scheduled` shows
    Unschedule { id: String },
    /// Send the scheduled messages that are due; launchd runs this
    #[command(hide = true)]
    RunScheduled,
    /// Show a chat's recent messages, oldest first, with each message's id
    Read {
        chat: String,
        #[arg(short = 'n', long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..))]
        count: u32,
    },
    /// Show the unread messages of each chat with unread messages, oldest first; marks nothing as read
    Unread {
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
    /// Outlook contacts
    Contacts {
        #[command(subcommand)]
        cmd: ContactCmd,
    },
    /// Microsoft To Do tasks
    Task {
        #[command(subcommand)]
        cmd: TaskCmd,
    },
}

#[derive(Subcommand)]
enum CalCmd {
    /// List events from now, or from --back days ago, for --days days
    List {
        #[arg(long, default_value_t = 7, value_parser = clap::value_parser!(u32).range(1..))]
        days: u32,
        /// Start this many days before now
        #[arg(long, default_value_t = 0)]
        back: u32,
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
    /// Show one event's details by id
    Show { id: String },
    /// Cancel an event you organize; notifies attendees
    Cancel {
        id: String,
        #[arg(long)]
        comment: Option<String>,
    },
    /// Respond to an event invite
    Respond {
        id: String,
        #[arg(value_enum)]
        response: Response,
        #[arg(long)]
        comment: Option<String>,
        /// do not send a response to the organizer
        #[arg(long = "no-notify")]
        no_notify: bool,
    },
    /// Delete an event; deleting a meeting you organize cancels it for attendees
    Delete { id: String },
}

#[derive(Clone, clap::ValueEnum)]
enum Response {
    Accept,
    Decline,
    Tentative,
}

impl Response {
    fn action(&self) -> &'static str {
        match self {
            Response::Accept => "accept",
            Response::Decline => "decline",
            Response::Tentative => "tentativelyAccept",
        }
    }
}

#[derive(Subcommand)]
enum ContactCmd {
    /// List your contacts
    List {
        #[arg(short = 'n', long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..))]
        count: u32,
    },
    /// Add a contact
    Add {
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        given: Option<String>,
        #[arg(long)]
        surname: Option<String>,
        #[arg(long = "email")]
        email: Vec<String>,
        #[arg(long = "phone")]
        phone: Vec<String>,
    },
    /// Delete a contact by id
    Delete { id: String },
}

#[derive(Subcommand)]
enum TaskCmd {
    /// List your task lists
    Lists,
    /// List tasks in a list; defaults to your default list
    List {
        #[arg(long)]
        list: Option<String>,
    },
    /// Add a task
    Add {
        title: String,
        #[arg(long)]
        list: Option<String>,
        /// due date-time, e.g. 2026-12-10T17:00:00
        #[arg(long)]
        due: Option<String>,
    },
    /// Mark a task complete by id
    Done {
        id: String,
        #[arg(long)]
        list: Option<String>,
    },
    /// Delete a task by id
    Delete {
        id: String,
        #[arg(long)]
        list: Option<String>,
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
    // Rust ignores SIGPIPE, so a closed stdout makes println! panic after the work is done; restore
    // the default so a broken pipe exits quietly instead.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let cmd = Cli::parse().cmd;
    let client = Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("building HTTP client")?;
    match cmd {
        Cmd::Login => graph::login(&client),
        Cmd::Chats => chat::chats(&client),
        Cmd::Send { chat, message, attach, plain, at: None } => chat::send(&client, &chat, &message, &attach, plain),
        Cmd::Send { chat, message, attach, plain, at: Some(at) } => {
            schedule::add(&client, &chat, &message, &attach, plain, &at)
        }
        Cmd::Scheduled => schedule::list(),
        Cmd::Unschedule { id } => schedule::remove(&id),
        Cmd::RunScheduled => schedule::run(&client),
        Cmd::Read { chat, count } => messages::read(&client, &chat, count),
        Cmd::Unread { count } => messages::unread(&client, count),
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
            CalCmd::List { days, back } => calendar::list(&client, days, back),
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
            CalCmd::Show { id } => calendar::show(&client, &id),
            CalCmd::Cancel { id, comment } => calendar::cancel(&client, &id, comment.as_deref()),
            CalCmd::Respond { id, response, comment, no_notify } => {
                calendar::respond(&client, &id, response.action(), comment.as_deref(), !no_notify)
            }
            CalCmd::Delete { id } => calendar::delete(&client, &id),
        },
        Cmd::Contacts { cmd } => match cmd {
            ContactCmd::List { count } => contacts::list(&client, count),
            ContactCmd::Add { name, given, surname, email, phone } => contacts::add(
                &client,
                name.as_deref(),
                given.as_deref(),
                surname.as_deref(),
                &email,
                &phone,
            ),
            ContactCmd::Delete { id } => contacts::delete(&client, &id),
        },
        Cmd::Task { cmd } => match cmd {
            TaskCmd::Lists => tasks::lists(&client),
            TaskCmd::List { list } => tasks::list(&client, list.as_deref()),
            TaskCmd::Add { title, list, due } => {
                tasks::add(&client, &title, list.as_deref(), due.as_deref())
            }
            TaskCmd::Done { id, list } => tasks::done(&client, &id, list.as_deref()),
            TaskCmd::Delete { id, list } => tasks::delete(&client, &id, list.as_deref()),
        },
    }
}
