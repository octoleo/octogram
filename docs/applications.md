# Applications

Applications let an operator register a client once and give each installation its own access to the existing OctoGram API. The operator sets the allowed actions and chats. A user signs in to an existing Telegram account through a short-lived pairing session. The client decides how to present the application details, request agreement, render the QR code and display any subsequent Telegram challenges.

## Boundaries

- Keep application registration and policy changes local to the operator.
- Keep Telegram credentials, databases and sessions on the server. A client receives its own revocable credential and the API path for the verified account.
- Use the same scoped chat, message, event and media routes as CLI consumers. Ordinary API access does not confer permission to manage accounts or issue grants.
- Distinguish disconnecting a device from signing the Telegram account out. Protect other installations and existing CLI grants.
- Serve data only. OctoGram does not host login pages or dictate client presentation.
