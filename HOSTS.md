# Machine topology

Three interconnected machines. Which one am I on? `hostname` (or
`cat /etc/hostname`) — answers `deserts.mwaaa.fr` / `vm.mwaaa.fr`. `mwanartix`
does not resolve from anywhere.

| Host | What it is | Reachability |
| --- | --- | --- |
| `mwanartix` | the user's machine; holds the login keys and the sudo key (ssh-agent) | the client/origin — not remotely accessible |
| `deserts.mwaaa.fr` | GPU box: RTX 3080 Ti, llama.cpp router `127.0.0.1:8080`, SearXNG `127.0.0.1:8888` | ssh/scp from the others |
| `vm.mwaaa.fr` | 141.253.115.143; GTNH now lives at `/data/games/GTNH` | ssh/scp from the others |

Rules:

- **The human `mwa` account** ssh/scp's between the machines while the
  ssh-agent is available (forwarded from `mwanartix`; `~/.ssh/config` defines
  the `vm` and `deserts` aliases with `ForwardAgent yes`). If the agent is gone,
  **wait for the user to reconnect it** — do not attempt agent-based hops.
- **The `llm` service accounts** on deserts and vm have their own
  `ssh-mldsa44-ed25519` keys and can ssh to each other with plain key auth, no
  agent: on deserts `ssh vm`, on vm `ssh deserts` (both resolve to `User llm`).
  The VM's sshd is post-quantum-only; an ed25519 key is rejected there.
- **Reliability asymmetry:** `mwanartix` → deserts/vm is unreliable/flaky;
  deserts ↔ vm is reliable and fast. Prefer routing through deserts when both
  ends are reachable.
- **Root sudo** on deserts (and vm) is interactive via the forwarded agent
  (`sudo@mwanartix`, always needs local confirmation on the user's machine);
  `sudo -n` fails by design, `sudo -n -u serv` is passwordless. See
  `~/RUNBOOK.md` ("Root access") for the batch-then-wait policy when the
  user is unavailable.
- **Packages:** install from the distro repo with plain `sudo` (`pacman -S`
  on Artix, `apt-get install` on Ubuntu). Prefer a real package over
  unpacking an archive; the AVR toolchain (`avr-gcc`, `avr-binutils`,
  `avr-libc`) is a package on both hosts.