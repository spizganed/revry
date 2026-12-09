# Cloud bridge

`revry-cloud` drives `rclone`. The user never sees a command line or an rclone doc.

## Rclone and config

- Revry finds `rclone` in `PATH`. If none is there, it looks next to the Revry binary (`rclone`, then `../libexec/revry/rclone`).
- Revry has its own config file: `$XDG_CONFIG_HOME/revry/rclone.conf`. The mode is 0600. Every call passes `--config`. Revry never reads the global `rclone.conf`.
- Every call has stdin set to null. A call cannot wait for input.
- Short calls have a timeout. A call that runs too long is killed.
- Revry never logs tokens or secrets. `Debug` output hides secrets.

## OAuth (Drive, Dropbox, OneDrive)

The remote name is `revry_<provider>`. Revry deletes an old remote of that name first.

1. Revry runs `config create revry_<provider> <type> --non-interactive`.
2. rclone prints JSON: `State`, `Option` (the question), `Error`. An empty `State` means done.
3. Revry answers the question. `config_is_local` gets `true`. Other questions get the default, then the first example.
4. Revry runs `config update revry_<provider> --continue --state <State> --result <answer> --non-interactive`.
5. The turn with `config_is_local=true` starts a local web server and waits for the browser. rclone prints the consent URL on stderr (`go to the following link: http://127.0.0.1:53682/auth?...`).
6. Revry reads that line and calls the `on_url` callback. The UI opens the URL. rclone may also open the browser itself.
7. The browser calls back to localhost. rclone saves the token. The next turn has an empty `State`.

The browser step has a limit (300 s). When `rclone` asks for a pasted token (`config_token`), Revry returns an error. It needs a local browser.

Revry picks default answers for the OneDrive drive type and for the Drive team drive. A UI picker for these is future work.

### Google Drive credentials

rclone retired its shared Google client ID in 2026. Drive needs a client ID and secret. `connect_oauth` takes `OAuthCredentials`. With none set for Drive, it returns `DriveCredentialsRequired` and does not start rclone. The UI shows the error and asks for the user's own credentials in Advanced settings. Revry passes them as `client_id=` and `client_secret=` to `config create`.

A verified Revry-owned client is a product decision. See the open items in the milestone report.

## NAS (SFTP, WebDAV, SMB, S3)

`NasForm` has four fields: host, user, secret, path.

- SFTP: `host`, `user`, and `pass` or `key_file`.
- WebDAV: `url`, `vendor=other`, `user`, `pass`.
- SMB: `host`, `user`, `pass`.
- S3: `provider=Other`, `endpoint`, `access_key_id`, `secret_access_key`. The path is the bucket.

Passwords go through `rclone obscure -`. The plain text goes to stdin, not to arguments. rclone expects an obscured `pass`. S3 keys stay plain: rclone stores them plain.

The obscured value is not encryption. It is visible in the process list for a short time during `config create`.

`test_connection` runs `rclone lsd remote:path` with `--contimeout`, `--timeout` and an outer kill timer.

## Remotes

- `list_remotes()` runs `rclone listremotes`. It returns the remote names without the trailing `:`, sorted. Empty lines are skipped.
- `remove_remote(name)` runs `rclone config delete <name>`. A missing remote is not an error.
- `remote_label(name)` maps `revry_drive` to "Google Drive", and so on for the other Revry names. Any other name stays as it is. `OAuthProvider::label`, `NasKind::label` and the `ALL` arrays give the same names for the "Connect a provider" list.

## Upload

`upload(local_file, remote, folder, on_progress, cancel)` runs `rclone copyto <file> <remote>:<folder>/<name> --use-json-log --stats 1s -v`.

rclone prints stats at info level, so `-v` is required. Each stats line is JSON on stderr. The `stats` object has `bytes`, `totalBytes`, `speed` and `eta` (can be null). Revry maps it to `Progress`. An `error` level line becomes the error message if rclone exits with a failure.

A helper thread reads stderr and sends the parsed lines over a channel. The calling thread runs `on_progress` and checks the `cancel` flag about every 50 ms. When the flag is true, Revry kills and reaps rclone and returns `CloudError::Cancelled` ("upload cancelled"). It does not wait for the helper thread.

## Tests

`tests/fixtures/fake-rclone.sh` prints canned JSON and logs its arguments. The tests need no network and no real rclone. The UI tests use the same file.

- `config create <name> <type>` appends `[<name>]` and `type = <type>` to the config file. `config delete <name>` removes that section. `listremotes` prints `<name>:` for each section.
- `copyto` logs the source and its own `pid`. A source path with `fail` prints an error and exits 1. A source path with `slow` prints a stats line every 0.3 s for about 6 s, so a test can cancel it.
