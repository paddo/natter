# natter

Post and read Microsoft Teams chats from the command line, as yourself. No bot, no browser automation, no app registration.

## Install

```sh
cargo install --path .
```

## Use

```sh
natter login                        # sign in once with a device code
natter chats                        # list your recent chats
natter send "Release Chat" "ship it"  # match a chat by name, or pass a chat id
```

`login` opens a device-code sign-in and stores the resulting token in your OS keychain. `send` matches the chat by a case-insensitive substring of its name; a value containing a colon is treated as a chat id.

## How the auth works

Microsoft Graph is the supported API for sending chat messages, but many tenants require admin consent for the `Chat.ReadWrite` scope, which a plain sign-in cannot grant.

natter reaches Graph without that consent, by borrowing consent the Teams client already has:

1. A device-code sign-in against the first-party Teams client asks only for a Teams-native scope. That scope is already consented in the tenant, so no admin approval is prompted. The token returned is a [FOCI](https://github.com/secureworks/family-of-client-ids-research) family refresh token.
2. That refresh token is redeemed against a second first-party client for a Graph-audience token. FOCI carries the Teams client's existing consent onto Graph, so the issued token holds `Chat.ReadWrite` and `ChannelMessage.Send`.

Each redeem rotates the refresh token, so the sign-in lasts until the refresh token is revoked.

## Caveats

- The Graph endpoints are documented and supported. The FOCI auth bridge relies on undocumented first-party client behaviour, which Microsoft can change or close at any time.
- This acts as you, with your own credentials, on your own account. It is not a way around another tenant's policy, and it does not grant access you do not already have in the Teams client.

## License

MIT
