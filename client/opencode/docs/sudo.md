# Sudo

`sudo` goes through the approval broker.

- Run as the launcher: `sudo -u "$OPENCODE_LAUNCHER_USER" -- <command...>`
  (the variable is normally already set).
- Run as root: `sudo -- <command...>`, if the launcher's sudo rules allow it.
- Run as another account (for example `serv`): `sudo -u <user> -- <command...>`
  when the launcher's sudo rules allow it.

Add a short `-p "what this is for"` comment when useful; the launcher sees it
with the request. If approval times out or the user is away, do not retry in a
loop: collect the pending privileged commands and batch them in one request
when the user is back.

If a `sudo` call fails and you need to understand why, read `sudo-debug.md`.
