# natter

Microsoft Teams chats and Outlook mail from the command line, as yourself. No bot, no browser automation, no app registration.

## Install

```sh
cargo install --path .
```

macOS and Linux. Upgrading from a build that used the keychain? Run `natter login` once to store the token in the file, then `security delete-generic-password -s natter -a refresh_token` to remove the old keychain entry.

## Use

```sh
natter login                          # sign in once with a device code

# Teams
natter chats                          # list your chats with their ids
natter send "Release Chat" "ship it"  # match a chat by name, or pass a chat id
natter send "Release Chat" "notes" --attach notes.pdf   # repeat --attach for more files

# Outlook mail
natter mail list -n 20                              # recent inbox messages with their ids
natter mail list --folder sentitems                 # another folder
natter mail read <message-id>                       # headers and plain-text body
natter mail send --to a@b.com --cc c@d.com \
  --subject "hi" --body "..." --attach report.pdf   # repeat --to / --attach as needed
natter mail reply <message-id> --body "thanks"      # --all for reply-all; --attach to include a file
natter mail attachments <message-id>                # list attachments with their ids
natter mail download <message-id> --out ./dir       # all attachments; --attachment <id> for one
```

`login` opens a device-code sign-in and stores the refresh token in `~/.config/natter/refresh_token` (file mode 0600). A chat is matched by a case-insensitive substring of its name; a value starting with `19:` and containing `@` is treated as a chat id. Mail attachments at or above 3 MB upload through a Graph upload session. A Teams attachment uploads to your OneDrive `Microsoft Teams Chat Files` folder, as the Teams client does, and is shared read-only with the other chat members; a name clash gets a numbered copy rather than overwriting.

Message bodies (Teams `send`, mail `send` and `reply`) are rendered from Markdown, so ```code``` fences keep their whitespace, and `**bold**`, lists and links format. Pass `--plain` to send the text as typed.

## How the auth works

Microsoft Graph is the supported API for Teams and mail, but many tenants require admin consent for scopes like `Chat.ReadWrite` and `Mail.ReadWrite`, which a plain sign-in cannot grant.

natter reaches Graph without that consent, by borrowing consent the Teams client already has:

1. A device-code sign-in against the first-party Teams client asks only for a Teams-native scope. That scope is already consented in the tenant, so no admin approval is prompted. The token returned is a [FOCI](https://github.com/secureworks/family-of-client-ids-research) family refresh token.
2. That refresh token is redeemed against a second first-party client for a Graph-audience token. FOCI carries the Teams client's existing consent onto Graph, so the issued token holds `Chat.ReadWrite`, `Mail.ReadWrite`, `Mail.Send` and `Files.ReadWrite.All`.

Each redeem rotates the refresh token, so the sign-in lasts until the refresh token expires or is revoked.

## Caveats

- The Graph endpoints are documented and supported. The FOCI auth bridge relies on undocumented first-party client behaviour, which Microsoft can change or close at any time.
- This acts as you, with your own credentials, on your own account. It is not a way around another tenant's policy, and it does not grant access you do not already have in the Teams and Outlook clients.

## License

MIT
