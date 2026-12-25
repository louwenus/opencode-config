# Sudo debugging

Read this when a `sudo` command failed and the error is not obvious from the
first-level doc.

## How it works

The agent's `sudo` is a shim first in `PATH`. It sends the request to the
per-session broker running as the human launcher; the broker shows the actual
command and asks for approval, then executes it as the target user (directly
when targeting the launcher itself, otherwise through the launcher's real sudo
and askpass). There is no group pre-check: if the launcher's sudo rules allow
the target, sudo runs it (prompting for auth as configured); otherwise sudo
fails with its normal permission error. The approval window (10 min) is
separate from sudo's own authentication cache or key/fingerprint flow. Commands
without an explicit `-D <dir>` run in the launcher's home when the session cwd
is not enterable by the launcher.

Do not call `/usr/bin/sudo` to bypass the shim while debugging; inspect the
broker log and the returned error instead.

## Targets and options

- Targets: the launcher, root, or another existing account such as `serv`.
  Authorization is enforced by the broker approval and by the launcher's real
  sudo rules/auth; there is no distro-specific `wheel`/`sudo` group check.
- Supported/consumed options: `-u`/`--user`, `-n`/`--non-interactive`,
  `-p`/`--prompt`, `-D`/`--chdir`, `-b`/`--background`,
  `-E`/`--preserve-env`, `--no-tty`, `-T`/`--command-timeout` (parsed and
  ignored; no timeout is enforced), `-A`/`-S` (ignored; the broker owns auth).
- Dangerous or unsupported identity/tty options (`-i`, `-s`, `-l`, `-g`,
  `-U`, `-C`, `-R`, `-t`, ...) are refused.
- In the approval dialog, `-p` text is shown separately from the command.
- Running as the launcher only allows a direct command (harmless
  `-H`/`--set-home` is ignored).

## Useful checks

- Error `no OpenCode launcher session`: you are not in a launcher-managed
  session, so the shim has nowhere to send the request.
- Error `denied by the launcher` / timeout: approval was declined or not
  answered; batch pending commands instead of retrying.
- Error `approval required but -n was used`: `-n` does not pop up a prompt;
  omit `-n` when approval is needed.
- Server workspace broker log: `/run/opencode/workspaces/<key>/broker.log`
- Client local broker log: `~/.local/state/opencode/local-broker.log`
- Set `OPENCODE_LOCAL_BROKER_DISABLED=1` to bypass the local approval/askpass
  broker and fall back to the server-side display/TTY prompt.
