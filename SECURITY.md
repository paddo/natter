# Security

## Reporting a vulnerability

Please report security issues privately through a
[GitHub security advisory](https://github.com/paddo/natter/security/advisories/new),
not a public issue.

## The refresh token is a live credential

natter stores a Microsoft refresh token at `~/.config/natter/refresh_token`
(file mode 0600, under a 0700 directory). Anyone who can read that file can act
as you in Teams and Outlook until the token expires or is revoked. Each redeem
issues a new refresh token but does **not** revoke the previous one, so a leaked
token stays valid on its own — revoke a leaked sign-in from your account's
security settings, do not rely on rotation.

## Scope of access

natter acts only as the signed-in user, with that user's own consent. It grants
no access you do not already have in the Teams and Outlook clients, and it is
not a way around a tenant's policy.
