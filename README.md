# natter

Microsoft Teams and Outlook — chat, mail, calendar, contacts and tasks — from the command line, as yourself. No bot, no browser automation, no app registration.

> natter is an independent, unofficial tool. It is not affiliated with, endorsed by, or supported by Microsoft. It uses your own credentials and acts only as you. Use it in line with your organisation's policies, and at your own risk.

## Install

From crates.io:

```sh
cargo install natter-cli
```

Prebuilt binary (macOS arm64/x86_64, Linux x86_64):

```sh
curl -fsSL https://raw.githubusercontent.com/paddo/natter/main/install.sh | sh
```

From source:

```sh
cargo install --path .
```

macOS and Linux. Upgrading from a build that used the keychain? Run `natter login` once to store the token in the file, then `security delete-generic-password -s natter -a refresh_token` to remove the old keychain entry.

## Use

```sh
natter login                          # sign in once with a device code

# Teams
natter chats                          # list your chats with their ids; * marks a chat with unread messages
natter read "Release Chat" -n 50      # the last 50 messages, oldest first, each with its #id
natter unread -n 20                   # the unread messages of each unread chat, at most 20 per chat
natter download "Release Chat" 1700000000000 --out ./dir   # that message's files and pasted images
natter send "Release Chat" "ship it"  # match a chat by name, or pass a chat id
natter send "Release Chat" "notes" --attach notes.pdf   # repeat --attach for more files
natter send "Release Chat" "morning" --at 2026-12-07T08:00   # send later, local time (macOS)
natter scheduled                      # messages waiting to go, and any that failed, with their ids
natter unschedule <id>                # remove one

# Outlook mail
natter mail list -n 20                              # recent inbox messages with their ids
natter mail list --folder sentitems                 # another folder
natter mail read <message-id>                       # headers and plain-text body
natter mail send --to a@b.com --cc c@d.com \
  --subject "hi" --body "..." --attach report.pdf   # repeat --to / --attach as needed
natter mail reply <message-id> --body "thanks"      # --all for reply-all; --attach to include a file
natter mail attachments <message-id>                # list attachments with their ids
natter mail download <message-id> --out ./dir       # all attachments; --attachment <id> for one

# Outlook calendar
natter cal list --days 7                             # upcoming events with their ids
natter cal list --back 14 --days 14                  # the last two weeks' events
natter cal create --subject "Sync" \
  --start 2026-12-05T14:00:00 --end 2026-12-05T14:30:00 \
  --attendee a@b.com --online                        # repeat --attendee; --online adds a Teams link
natter cal show <event-id>                           # one event's details and join link
natter cal respond <event-id> accept                 # accept | decline | tentative; --comment, --no-notify
natter cal cancel <event-id> --comment "..."         # organizer cancels and notifies attendees
natter cal delete <event-id>                         # delete; cancels an organized meeting for attendees

# Outlook contacts
natter contacts list -n 50                           # your contacts with their ids
natter contacts add --name "Jo Bloggs" --email jo@b.com --phone "+61 400 000 000"
natter contacts delete <contact-id>

# Microsoft To Do
natter task lists                                    # your task lists
natter task list                                     # default list; --list "Name" for another
natter task add "Buy milk" --due 2026-12-10T17:00:00 # --list targets a non-default list
natter task done <task-id>                           # mark complete
natter task delete <task-id>                          # remove
```

`login` opens a device-code sign-in and stores the refresh token in `~/.config/natter/refresh_token` (file mode 0600). A chat is matched by a case-insensitive substring of its name, and a name equal to one chat's whole name picks that chat even when it is part of others; a value starting with `19:` and containing `@` is treated as a chat id.

`read` prints each message's UTC time, sender and id, the text converted from Teams' HTML, a reply's quoted preview as `> `, and `[file] name`, `[image]` or `[card]` for what it carries. System events show in brackets, such as `[call ended]`. `unread` prints, for each chat that `chats` marks with `*`, that chat's line and then its unread messages in the `read` format, oldest first. It reads the newest `-n` messages of each chat (default 20) and shows those newer than the chat's read time. It marks nothing as read. A chat it cannot read gets its line on stdout and an error on stderr, and the other chats still print. With no unread chat it prints `no unread messages`. `download` saves a message's shared files, fetched from the sender's OneDrive or SharePoint through Graph's shares API, and its pasted images. A name that is taken gets a numbered copy. A meeting chat you are not on the roster of answers 403. Meeting recordings and transcripts need a scope natter does not have. Mail attachments at or above 3 MB upload through a Graph upload session. A Teams attachment uploads to your OneDrive `Microsoft Teams Chat Files` folder, as the Teams client does, and is shared read-only with the other chat members; a name clash gets a numbered copy rather than overwriting.

Message bodies (Teams `send`, mail `send` and `reply`, calendar `create`) are rendered from Markdown, so ```code``` fences keep their whitespace, and `**bold**`, lists and links format. Pass `--plain` to send the text as typed.

Graph has no scheduled send for chats, so `send --at` keeps the message on this Mac, in `~/.config/natter/scheduled`, and a launchd agent checks once a minute while any message waits. The Mac must be on and you must be logged in. If it is asleep or off at that time, the message goes when it is back, up to 12 hours late; after that it is not sent. A message is tried once: if a send fails, a notification says so and `scheduled` shows the error. `unknown` there means the run stopped part-way, so read the chat before you send again. An attachment is read at send time, so leave the file where it is.

`cal list` shows events in the machine's time zone. `--back` starts the window that many days before now. `cal create` invites each `--attendee` by email, and `--online` makes it a Teams meeting with a join link; times take the machine's time zone (from `/etc/localtime`) unless you pass `--tz`. `cal respond`, `cancel` and `delete` act on an event by id.

`contacts` and `task` work your Outlook contacts and Microsoft To Do. A task list is matched by a case-insensitive substring of its name, or defaults to your default list; `task done` and `task delete` take a task id from `task list`.

## How the auth works

Microsoft Graph is the supported API for Teams and mail, but many tenants require admin consent for scopes like `Chat.ReadWrite` and `Mail.ReadWrite`, which a plain sign-in cannot grant.

natter reaches Graph without that consent, by borrowing consent the Teams client already has:

1. A device-code sign-in against the first-party Teams client asks only for a Teams-native scope. That scope is already consented in the tenant, so no admin approval is prompted. The token returned is a [FOCI](https://github.com/secureworks/family-of-client-ids-research) family refresh token.
2. That refresh token is redeemed against a second first-party client for a Graph-audience token. FOCI carries the Teams client's existing consent onto Graph, so the issued token holds `Chat.ReadWrite`, `Mail.ReadWrite`, `Mail.Send`, `Files.ReadWrite.All`, `Calendars.ReadWrite`, `Contacts.ReadWrite` and `Tasks.ReadWrite`.

Each redeem rotates the refresh token, so the sign-in lasts until the refresh token expires or is revoked.

## Caveats

- The Graph endpoints are documented and supported. The FOCI auth bridge relies on undocumented first-party client behaviour, which Microsoft can change or close at any time.
- This acts as you, with your own credentials, on your own account. It is not a way around another tenant's policy, and it does not grant access you do not already have in the Teams and Outlook clients.
- The Graph token carries `Files.ReadWrite.All`, so it reaches all your OneDrive and SharePoint files, not only Teams and mail. A tenant that restricts any requested scope breaks the commands that need it.
- The refresh token in `~/.config/natter/refresh_token` is a bearer credential; anyone who reads it can act as you until it expires or is revoked. A redeem issues a new refresh token but does not revoke the old one, so revoke a leaked sign-in from your account's security settings.

## License

MIT
