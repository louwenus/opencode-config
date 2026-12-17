# Launcher and privileged commands

This OpenCode session runs as the `llm` service account. The human who launched
it is recorded in `$OPENCODE_LAUNCHER_FILE` (a JSON file), in
`$OPENCODE_LAUNCHER_USER`, and in `$OPENCODE_LAUNCHER_UID`.

Read the launcher file at startup if you need it:

```sh
cat "$OPENCODE_LAUNCHER_FILE"
```

## Running commands as the launcher

Use the provided `sudo` shim (it is first in `PATH`). It forwards the request
to a broker running as the launcher, which shows the exact command and asks for
approval. The approval dialog is normally shown by the launcher's local broker
on the launcher's own machine (forwarded over SSH), so it does not need an X11
session on this host.

- Run as the launcher:

  ```sh
  sudo -u "$OPENCODE_LAUNCHER_USER" -- <command...>
  ```

- Run as root, only if the launcher is in the `wheel` group:

  ```sh
  sudo -- <command...>
  ```

Only the launcher and root (when the launcher is in `wheel`) are valid targets.
The broker offers **Approve once**, **Deny**, and **Accept for 10 min**. The
10-minute window is separate from sudo's own authentication cache. If sudo
needs authentication, it will prompt separately (password or the launcher's
configured key/touch flow).

Do not call `/usr/bin/sudo` directly and do not try to bypass the shim; only
the launcher or root are valid targets, and every request is shown to the
launcher.

## Supported options

- `-u USER` / `--user=USER`: target the launcher (or root).
- `-n` / `--non-interactive`: fail instead of showing an approval prompt.
- `-p TEXT` / `--prompt=TEXT`: extra prompt text shown to the launcher.
- `-D DIR` / `--chdir=DIR`: run the command in `DIR`.
- `-b` / `--background`: start the command detached.
- `-E` / `--preserve-env[=LIST]`: forward the agent's environment.
- `--no-tty`: do not fall back to a TTY approval prompt.
- `-A` / `-S`: ignored; the broker owns authentication.

Dangerous identity or tty options such as `-i`, `-s`, `-l`, `-g`, `-U`, `-C`,
`-R`, and `-t` are refused.

## Working directory

The launcher's home is usually not readable by `llm`. If OpenCode started in
`/home/llm` instead of your project directory, use
`sudo -u "$OPENCODE_LAUNCHER_USER"` for files owned by the launcher, or run
OpenCode from a directory that is readable by `llm`.
