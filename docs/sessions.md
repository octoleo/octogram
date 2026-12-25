# Start from a Telegram session

Use a session package to sign in at a trusted terminal and start a headless
server elsewhere. Each package carries a new Telegram authorization for one
user. It contains the Telegram credentials, database key, account ID and
TDLib state. Configure OctoGram tokens, OIDC grants and webhooks on the
destination. For a running installation, [back up the data
volume](docker.md#back-up-and-upgrade) to preserve those settings.

For [multiple accounts](managed.md#import-instead-of-signing-in), pass these
same files to `octogram account add NAME` for each user. Then run one
`octogram serve --managed` without bootstrap credentials.

## Prepare the package

Use **one** of these commands on a trusted Linux machine. Choose a new
private output directory outside the checkout. The script creates it with
mode 0700. It never reads your existing server profile.

| Installation | Command |
| --- | --- |
| APT or Arch Linux | `octogram-session-setup octogram "$HOME/octogram-session"` |
| Checkout with a release build | `bash scripts/session-setup.sh target/release/octogram "$HOME/octogram-session"` |
| Extracted binary archive | `bash scripts/session-setup.sh ./octogram "$HOME/octogram-session"` |
| AppImage | `./OctoGram-0.5.0-x86_64.AppImage session-setup "$HOME/octogram-session"` |

You need Bash, coreutils, OpenSSL, GnuPG, GNU tar and the executable with
TDLib. Enter your Telegram application ID and hash, phone number, login code
and two-step password if requested. The script closes the session before
packaging it. It does not need a second user, channel or group.

- `session.tar.gpg` is the encrypted package. Use a local file or upload
  only this file to a private HTTPS location.
- `session.key` is its decryption key. Transfer it separately and keep it
  readable only by the service user (mode 0600). Keep both files out of
  source control and shared logs.

Together the files give access to a signed-in Telegram device. Avoid running
copies of the same authorization concurrently. Telegram can invalidate it
with [AUTH_KEY_DUPLICATED](https://core.telegram.org/api/errors#406-not-acceptable).
To run the same Telegram user on two hosts, generate an independent login
for each. OctoGram does not track deployments on other machines.

## Start on Linux

For Docker use the [Compose import instructions](docker.md#start-from-an-encrypted-session-package).
For a native service, use an ordinary Linux user, an empty private state
directory on protected storage and the same state path for all commands.
Stop a running service before using the foreground examples.

**Local package**

```bash
octogram serve \
    --session-file "$HOME/octogram-session/session.tar.gpg" \
    --session-key-file "$HOME/octogram-session/session.key"
```

**Direct HTTPS download**

```bash
(
    read -rsp 'Direct HTTPS URL: ' OCTOGRAM_SESSION_URL
    printf '\n'
    export OCTOGRAM_SESSION_URL
    octogram serve --session-key-file "$HOME/octogram-session/session.key"
)
```

A URL must return the encrypted bytes in one GET with HTTP 200, within
60 seconds. A browser sign-in page or redirect won't work. Protect private
URLs from process inspection and logs. A private CA can be supplied as a
PEM bundle via `SSL_CERT_FILE`. The encrypted input is limited to 256 MiB
and the decrypted tar to 512 MiB. Leave space for both and for the imported
files on the destination filesystem.

From a second terminal, check `octogram healthcheck`. Once ready, press
Ctrl+C in the first terminal and run `octogram serve` again without any
import settings, or start the packaged user service.

```bash
systemctl --user daemon-reload
systemctl --user enable --now octogram.service
octogram healthcheck
```

The service may take a moment to connect. Run `octogram healthcheck` again
after startup if needed. Use the [CLI](../README.md#4-read-one-chat) to grant
each consumer access to the chats it needs.

## Configure first start through systemd

Alternatively, the packaged unit can do the import itself. Add the settings
to `~/.config/octogram/environment` (0600) before first start. Use absolute
paths, one setting per line, with no shell variable expansion. The following
Bash block makes a **new** environment file for a local package. It refuses
to replace an existing file.

```bash
(
    set -euC
    umask 077
    mkdir -p "$HOME/.config/octogram"
    printf 'OCTOGRAM_SESSION_FILE=%s\nOCTOGRAM_SESSION_KEY_FILE=%s\n' \
        "$HOME/octogram-session/session.tar.gpg" "$HOME/octogram-session/session.key" \
        > "$HOME/.config/octogram/environment"
)
```

Start the unit as above. Once healthy, remove the import settings from
the environment file. Keep other service settings in place.

| Flag on `serve` | Environment variable | Use |
| --- | --- | --- |
| `--session-file` | `OCTOGRAM_SESSION_FILE` | Local archive, mutually exclusive with URL |
| `--session-url` | `OCTOGRAM_SESSION_URL` | Direct HTTPS download |
| `--session-key-file` | `OCTOGRAM_SESSION_KEY_FILE` | Separate local key file |
| `--session-profile` | `OCTOGRAM_SESSION_PROFILE` | Only needed to choose `b` in a two-account [LiveTest package](live-test.md). Defaults to `a`. |

A regular package needs no profile selector. For a named encrypted account
on a Linux host with FUSE, specify `--account work` before `serve` and use
the same name on the CLI. This local account name is independent of the
LiveTest selector. See [named accounts](operations.md#named-encrypted-accounts)
for the service and mount requirements.

## Persistence and failure handling

On successful verification, the selected account is installed under
`session/` within the configured state directory. The private staging area
is removed on normal exit. Leave the state path unchanged. All CLI commands
find the imported account automatically. Keep the whole directory, including
hidden files, when backing up. The service verifies the Telegram user
and active login before accepting HTTP requests.

After initialization, OctoGram uses local state on every restart, even if
the URL has expired or the original key has been removed. Supplying another
package will not replace a configured account. An incomplete directory is
left in place for inspection. A wrong key, corrupt download or unexpected
archive member prevents import. Correct the input and retry with an empty
destination. After a confirmed Telegram logout, use `octogram setup` to sign
in again, or provision a fresh directory with a new session package.
