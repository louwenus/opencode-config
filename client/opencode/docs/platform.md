# Platform and packages

Discover facts only when the task needs them; do not probe on every task.
Run once per task/session and reuse the result:

```sh
sh ~/.config/opencode/docs/detect-env.sh
```

It prints compact facts: `host`, `user`, `os`, `kernel`, `pkg` (package
manager), `init`, and `launcher` / `launcher_user` when running under the
OpenCode launcher.

Install tools from the distro repositories; prefer a real package over
hand-unpacking an archive. Use the detected `pkg`:

- `pacman` → `sudo pacman -S <package>`
- `apt-get` → `sudo apt-get install <package>`
- otherwise use the matching manager for the detected `pkg` value.

If the script is unavailable, check manually:

```sh
hostname; cat /etc/os-release 2>/dev/null
command -v pacman apt-get dnf apk brew
command -v systemctl rc-service
printf '%s\n' "${OPENCODE_LAUNCHER_USER:-}"
```

For host topology and SSH rules, read `hosts.md`.

## Machine-local `~/RUNBOOK.md`

`~/RUNBOOK.md` is for durable, machine-specific knowledge that does not belong
in this repo: local service paths, model launch flags, ports, package quirks,
workarounds, and other host facts worth reusing later. It is optional and may
not exist yet.

- If it exists, read only the relevant section before changing host services;
  do not preload the whole file for unrelated tasks.
- When you discover a durable fact or fix for this host, append or update a
  short entry (create the file if missing and this account can write it):
  ```markdown
  ## <topic> (YYYY-MM-DD)
  - Context:
  - Command/finding:
  - Verify:
  ```
- Keep entries concise and host-specific. Do not duplicate topology in
  `hosts.md` or generic package rules here.
- Never overwrite unrelated existing content. If this account cannot write it,
  report the exact note for the user to add instead.
