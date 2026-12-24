# natter for agents

natter is a command-line tool for Microsoft Teams and Outlook. It acts as the
signed-in user through Microsoft Graph. There is no MCP server; drive it by
running the `natter` binary and reading stdout.

## Prerequisites

The user runs `natter login` once. After that, every command works. A command
that prints `not signed in; run `natter login`` means no valid token.

## Output contract

Each command prints plain text to stdout and exits 0 on success. A failure
prints `Error: ...` to stderr and exits non-zero. List commands print one item
per line; the last whitespace-separated field is the id to pass to other
commands. A leading `*` in `chats` and `mail list` marks an unread item.

When Graph rate limits a request, the command waits for as long as Graph asks, up to
60 seconds a time, and tries again up to three times. It prints a note to stderr
each time. A `429` error means the retries ran out, the wait was longer or Graph gave no usable
wait.

## Ids

- Chat: `19:...@thread.v2` (group) or `19:...@unq.gbl.spaces` (one-on-one).
  `send`, `read` and `download` also accept a case-insensitive substring of the
  chat name; an exact name wins over a partial one.
- Message, mail, event, contact and task ids come from the matching `list` or
  `read` command. Pass them verbatim.

## Commands

Teams:
```
natter chats
natter send <chat> <message> [--attach <file>]... [--plain] [--at <local>]
natter scheduled
natter unschedule <id>
natter read <chat> [-n <count>]
natter unread [-n <count>]
natter download <chat> <message-id> [--out <dir>]
```

Mail:
```
natter mail list [--folder <name>] [-n <count>]
natter mail read <message-id>
natter mail send --to <addr>... [--cc <addr>]... [--bcc <addr>]... --subject <s> --body <b> [--attach <file>]... [--plain]
natter mail reply <message-id> --body <b> [--all] [--attach <file>]... [--plain]
natter mail attachments <message-id>
natter mail download <message-id> [--attachment <id>] [--out <dir>]
```

Calendar:
```
natter cal list [--days <n>] [--back <n>]
natter cal create --subject <s> --start <local> --end <local> [--attendee <addr>]... [--online] [--location <l>] [--body <b>] [--tz <zone>] [--plain]
natter cal show <event-id>
natter cal respond <event-id> <accept|decline|tentative> [--comment <c>] [--no-notify]
natter cal cancel <event-id> [--comment <c>]
natter cal delete <event-id>
```

Contacts:
```
natter contacts list [-n <count>]
natter contacts add [--name <n>] [--given <g>] [--surname <s>] [--email <addr>]... [--phone <p>]...
natter contacts delete <contact-id>
```

Tasks (Microsoft To Do):
```
natter task lists
natter task list [--list <name>]
natter task add <title> [--list <name>] [--due <local>]
natter task done <task-id> [--list <name>]
natter task delete <task-id> [--list <name>]
```

## Notes

- `natter unread` answers "what is unread"; it marks nothing as read.
- Date-times (`--start`, `--end`, `--due`) are local wall-clock, e.g.
  `2026-12-05T14:00:00`. The time zone is the machine's unless `--tz` is set.
- Message and mail bodies render Markdown; `--plain` sends the text as typed.
- Sending a message, mail, invite or response reaches other people. Confirm with
  the user before any send on their behalf.
