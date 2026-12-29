# ananicy-rs and ananicy-cpp: Compatibility audit — maintainer notes

> This is the full audit behind the short
> [user-facing migration guide](../COMPATIBILITY.md): the differences, what
> was verified equivalent, what this daemon adds, and what it deliberately
> does not reproduce. It records decisions and evidence for maintainers, not
> instructions for operators.

While `ananicy-rs` aims for high behavioral compatibility with the reference `ananicy-cpp` implementation, there are several intentional differences you should be aware of when installing, configuring, or running the daemon. This document highlights the changes that affect end users.

It also records the other two directions, because a reader asking "does this daemon do X, and will it
behave the same?" should not have to infer the answer from a silence. **§1–§6** are the differences,
**§7** is what was checked and found equivalent, **§8** is what this daemon adds, and **§9** is the
short list of what it lacks. Only §1–§6 are differences; the rest are the evidence around them.

Where a difference here is a compatibility requirement — behaviour `ananicy-rs` keeps on purpose so that existing configuration and rule files keep working — it is pinned by a test in the component that owns the behaviour. See [TESTING.md](../TESTING.md) for the test layout; the test suite itself never runs `ananicy-cpp`.

## 1. Project Identity and Configuration

To allow both implementations to coexist on the same system without colliding, `ananicy-rs` uses its own namespaces for binaries, services, and environment variables:

- **Binary Name:** `ananicy-rs` (instead of `ananicy-cpp`)
- **Systemd Unit:** `ananicy-rs.service` (instead of `ananicy-cpp.service`)
- **Unit memory limits:** the reference's unit sets `MemoryHigh=16M` and `MemoryMax=64M`; this one sets `32M` and the same `64M` cap. The reclaim-loop figures below were first recorded in `a2c5f19` (2026-09-28). `MemoryHigh` is not a limit in the way `MemoryMax` is — exceeding it fails nothing, it makes the kernel *reclaim*, and the only memory this cgroup can reclaim is the daemon's own page cache and heap. At 16M, against a working set of about 34M, that put the daemon in a loop where every page it touched was discarded and fetched again: 3.66 GB read from the root filesystem in twenty minutes, 90% of its page faults going to disk, and a start-up measured in minutes. 32M is more than twice what the daemon keeps resident, so that loop cannot form; what it does allow is a load to push the cgroup over the line for a moment, which costs a little I/O while the transient work of loading is reclaimed and stops as soon as it is done. The resident set grows with the rule count, so this is not a constant to copy — [Memory](./MEMORY.md) has the measurements and `ananicy-rs debug memory` checks yours.
- **Environment Variables:** 
  - `ANANICY_RS_CONF` overrides the default config file path (defaults to `/etc/ananicy.d/ananicy.conf`).
  - `ANANICY_RS_CONFDIR` overrides the default config directory (defaults to `/etc/ananicy.d`).

*(Note: The default paths for the configuration files themselves remain exactly the same as in `ananicy-cpp`.)*

## 2. Command Line Interface (CLI)

`ananicy-rs` uses a more structured subcommand model for its CLI arguments rather than positional strings:
- Use `ananicy-rs start` instead of `ananicy-cpp start`.
- Use `ananicy-rs dump <rules|types|cgroups|proc|autogroup>` instead of `ananicy-cpp dump <target>`.
- Both spellings of `--manual-scanning` are accepted, but they now only lower the daemon's own nice value to 19. The `/proc` refresh runs unconditionally, unlike the flag-gated scan in `ananicy-cpp`.
- `ananicy-rs` decides by itself whether to integrate with a service manager
  (journald logging plus `sd_notify`). `--systemd` forces that behaviour on and
  `--no-systemd` forces it off, so unit files and packaging do not need to pass
  anything. See the [systemd Reference](../SYSTEMD.md).


## 3. Reload Mechanism (`--reload`)

- **ananicy-cpp:** Uses a cooperative polling mechanism via shared memory. When you trigger a reload, the daemon checks for the signal every second, which can cause a slight delay.
- **ananicy-rs:** Uses the standard `SIGUSR1` signal (not a POSIX real-time signal). Configuration reloads happen **instantaneously**, independent of the main loop's scheduling. The rule, type and cgroup files are reloaded too — `ananicy-cpp` reloads only the configuration — including `check_freq` (§5).

## 4. Cgroup v2 Delegation and Ownership

`ananicy-rs` follows the cgroup-v2 single-writer model and distinguishes structural ownership from optional resource tuning:

- **Delegated structural ownership:** The packaged systemd unit sets `Delegate=yes`. Within the service's delegated subtree, `ananicy-rs` may create cgroups, enable supported controllers, move processes, and apply `CPUQuota`/`CPUWeight`.
- **Foreign structural protection:** It refuses to create foreign cgroups, enable foreign `cgroup.subtree_control`, write foreign `cpu.max`, or move processes into foreign cgroups.
- **Optional resource tuning:** It may attempt an already-existing `cpu.weight` or `cpu.shares` write in a foreign cgroup when the kernel exposes that controller. It does not create the file or enable the controller; an absent file is an expected DEBUG-level skip.
- **`nice` mirror scope:** On cgroup v2, an applied `nice` value is mirrored into the `cpu.weight` of the cgroup the process *already* belongs to. That is a cgroup write, so it also reweights the other tasks sharing that cgroup — for a desktop application typically its whole systemd session scope. `ananicy-cpp` only calls `setpriority(2)` and has no such side effect. Set `apply_cpu_weight_from_nice = false` in `ananicy.conf` to keep the `nice` value and drop the mirror. The mirror is skipped for realtime tasks, for which `cpu.weight` has no effect. See [Configuration and Rules](../CONFIGURATION.md#the-nice--cpuweight-mirror).
- **Scope of `Delegate=yes`:** Delegation applies only to the `ananicy-rs.service` subtree, not `user.slice`, desktop session scopes, or other systemd units.
- **Transient scopes:** Running manually from a terminal leaves the daemon in a systemd-managed transient scope, so it cannot safely perform delegated structural mutations.
- **Where a rule's cgroup lands:** A rule's `cgroup` name is resolved relative to the delegated subtree, so `{"cgroup": "cpu80"}` creates `/sys/fs/cgroup/system.slice/ananicy-rs.service/cpu80` where `ananicy-cpp` creates `/sys/fs/cgroup/cpu80`. A name that starts with `/` is resolved from the hierarchy root instead. The consequence for a rule set written for the reference is that a `cgroup` naming a cgroup somebody else manages — the reference's README suggests that cgroups "can be any cgroup, including those created outside ananicy-cpp" — is refused rather than used.

## 5. Process and Rule Handling Improvements

- **Rule Load Determinism:** If multiple rule files have the same name, `ananicy-cpp` relies on the OS filesystem iteration order (which is non-deterministic). `ananicy-rs` explicitly sorts files alphabetically before loading, guaranteeing deterministic rule application across different machines.
- **Process ID (PID) Safety:** When moving processes into cgroups, `ananicy-rs` checks the process start time before and after the operation. Every event is also re-checked immediately before rule application, so a recycled PID is left untouched (events with no start time, such as BPF, are still tuned). Netlink dedup includes the start time, so a recycled PID with the same name is reported again.
- **BPF to Netlink Fallback:** If `ananicy-rs` is compiled with eBPF support but the kernel restricts it or fails to load it at runtime, the daemon will gracefully degrade to the Netlink-based process monitor instead of crashing.
- **Netlink Overrun Recovery:** If the Netlink listener is overwhelmed and drops events (`ENOBUFS`), `ananicy-cpp` reconnects; `ananicy-rs` likewise stays running, falls back to a rate-limited full `procfs` scan, waits briefly, and reconnects.
- **Startup Cgroup Detection:** On systems where cgroup filesystems mount slightly after the daemon starts during early boot, `ananicy-cpp` may fail to detect cgroups. `ananicy-rs` implements a retry loop (up to ~10 seconds) to wait for cgroup mounts to become available before giving up.
- **Resilient Priority Application:** If standard process priority adjustments (like `nice` values) are rejected by the kernel (e.g., due to Permission Denied), `ananicy-cpp` aborts applying the rule entirely. `ananicy-rs` will log the failure but continue executing, ensuring that the `cgroup_realtime_workaround` (if enabled in your config) is still applied.
- **Realtime tasks and the `nice` mirror:** With `cgroup_realtime_workaround` on, the rule's `cgroup` attribute is skipped unconditionally for realtime tasks on cgroup v2; `CONFIG_RT_GROUP_SCHED=y` decides only whether the `cpu.max` diagnostic matters. The `nice` → `cpu.weight` mirror is also skipped for realtime tasks, independently of that option, because `cpu.weight` affects only fair-class tasks. Realtime status is re-read after `set_sched` succeeds and before the mirror and `cgroup` decisions, so a rule that itself makes a CFS task realtime skips both in the same event — an improvement over both upstream daemons' earlier sampling.
- **Unconditional Regex Support:** While `ananicy-cpp` treats regex support as an optional compile-time dependency, `ananicy-rs` includes it unconditionally by default, as the Rust regex engine is lightweight and avoids the complexities of maintaining a separate feature-gated build variant. It is also pure Rust, so it needs no system library and no pkg-config probe.
- **NixOS wrapper executables:** A process whose name starts with `.` and ends with `-wrapped` (how NixOS names the real binary of a shell-script wrapper) is looked up without the leading `.` and the `-wrapped` suffix, so the rule written for the program inside the wrapper applies. `ananicy-cpp` matches the literal name and finds nothing.
- **Strict Success Semantics:** When `log_applied_rule` is enabled, `ananicy-cpp` logs the rule application message *before* applying the rule attributes. If the application fails, a false positive success message remains in the log. `ananicy-rs` intentionally emits the message only after all enabled rule attributes complete successfully; partial, skipped, and failed applications are reported separately. Rust also keeps the opt-in applied-rule event independent of its separate debug rule-match event.
- **Live Log-Level Reload:** `ananicy-rs` applies a reloaded `loglevel` to the active filter, while `ananicy-cpp` retains its original process-wide level. Because Rust uses `tracing`, its supported `critical` configuration value is an error-threshold alias rather than a distinct emitted severity; Rust also accepts case-insensitive names and the legacy `fatal` alias.
- **Reload Scope:** `ananicy-rs` reloads global configuration values *and* the rule, type and cgroup files; `ananicy-cpp` reloads only the configuration. The rule set is rebuilt and swapped in atomically, so a process being matched during a reload is matched against one consistent set rather than a mixture. Cgroups named by newly added `.cgroups` entries are created, since a restart would have made them. All configuration values, including `check_freq`, are read from the current snapshot; `check_freq` is re-read on each tick of the always-on refresh, so reload takes effect without a restart.
- **`CPUWeight`:** `ananicy-cpp` reads only `CPUQuota` from a `.cgroups` rule and says so; `ananicy-rs` also honours `CPUWeight`, which its configuration reference has documented all along.
- **`apply_cpu_weight_from_nice` and `foreign_cgroup_cpu_weight_policy`:** `ananicy.conf` keys with no counterpart in `ananicy-cpp`. `apply_cpu_weight_from_nice` gates the `nice` → `cpu.weight` mirror described in §4 (on by default). `foreign_cgroup_cpu_weight_policy` (`allow` | `warn` | `skip`, default `warn`) controls whether that mirror writes outside the delegated subtree; `allow` works because root has permission, **not** because systemd stays out of the way — systemd may still overwrite foreign `cpu.weight` on unit reload or property updates unless the cgroup is unmanaged. Rule-driven `.cgroups` weight writes are always Owned-only.
- **`check_disks_schedulers`:** `ananicy-cpp` has no start-up check for block devices on a scheduler that cannot honour `ioclass`/`ionice`, although the key is in its own `test-readfile.txt` fixture. Restored from the original Ananicy, where it shipped enabled; read-only, defaults to on. It accepts `mq-deadline`, which the kernel does honour and the original's CFQ/BFQ note predates, so it stays quiet on the NVMe machines that make up most of what it sees; the note in `docs/CONFIGURATION.md` that has always said CFQ/BFQ was corrected with it.
- **`--benchmark-count`:** `ananicy-cpp` compares the count in its main loop, so it keeps running for a whole `check_freq` interval (a minute by default) after reaching it. `ananicy-rs` stops as soon as the worker reaches it, which is a few milliseconds later.
- **An unknown action:** `ananicy-cpp` logs `Unknown action requested` and then starts the daemon anyway. `ananicy-rs` exits 1.
- **Exit codes for a misused `dump`:** `ananicy-cpp` exits 1 for a missing or unknown sub-action; `ananicy-rs` exits 2, the code it uses for every usage error. `--reload` exits 1 in both.
- **`--force-remove-semaphore` on a name that is not there:** `ananicy-cpp` prints the errno and exits 1 for any `shm_unlink(3)` that does not succeed (`main.cpp:115-119`), which includes the `ENOENT` of a name that was never created. `ananicy-rs` exits 0: the status answers "is a stale object still there?", and a name that is not there is the answer "no". A name that cannot be *unlinked* still exits 1, as it does in the reference.
- **`--force-remove-semaphore` on a running daemon's object:** `ananicy-cpp` unlinks whatever carries the name, which unaddresses a daemon that is still running — the next start creates a second object and two daemons then tune the same machine. `ananicy-rs` takes a nonblocking exclusive `flock` on the object and refuses when the lock is held, naming the PID stored in it. An unlocked object is treated as stale and unlinked regardless of the PID it contains, so a squatted object no longer blocks startup. The object outlives a crash but not a clean exit.
- **The cpuset CPU bound:** a rule's `cpuset` is validated against at least 1024 CPUs, so a CPU index above the configured count is accepted as long as it is below 1024. `ananicy-cpp` validates against the configured count alone (`sysconf(_SC_NPROCESSORS_CONF)`), which is also what it parses a cpuset with.
- **`CPUQuota` arithmetic:** both compute the quota as a period times the number of online CPUs times the percentage (`ananicy-rs` parses `/sys/devices/system/cpu/online` with a `sysconf(_SC_NPROCESSORS_ONLN)` fallback rather than affinity/quota-limited `available_parallelism()`).
- **Netlink receive buffer:** `ananicy-rs` asks for 8 MiB and logs a warning if the kernel refuses, and it drains the socket through `epoll` with a 100 ms tick where `ananicy-cpp` uses a 500 ms `SO_RCVTIMEO`. Fewer overruns, at the cost of a slightly more active loop. After a reconnect the reference keeps its "same pid as last time" filter, this daemon starts over, so one process can be reported twice.
- **The `Fork` event is not read from `/proc`:** for the ordinary way a program starts, the proc connector delivers `FORK(p)`, `EXEC(p)` and `COMM(p)` for the same pid, and this daemon now reads `/proc` for the last two only. At `FORK` time the child has not run `execve(2)`, so its `mm` is still a copy of the parent's and `/proc/<child>/cmdline` is the parent's own — the read cannot return the child's name. It used to be made anyway, so a normal program start cost three of them, at roughly 10 us each, for the one that mattered. The observable consequence is narrow: **a process that forks and never execs — a shell subshell, a background job — is no longer reported to the rule engine at all**, where before it was reported under its parent's name. Its tuning is unchanged, because `fork(2)` copies nice, latency_nice, `sched`/`rtprio`, ioclass/ionice, `oom_score_adj`, cgroup membership and affinity from parent to child, so re-applying the parent's rule to it was writing the values it already had. What is gone is the redundant re-application, not an effect. The `Exec` that follows a `Fork` is still read, and `COMM` is still read, because a process can rename itself without execing; the deduplication that drops the `COMM`-after-`EXEC` repeat is unchanged.
- **`dump proc`:** the entries carry one field the reference does not have, `rule`, naming the rule that matched the process. An entry whose policy could not be read says `sched: "unknown"` where the reference reports the zeroed `normal`.
- **`debug cgroups`:** reads the process' cgroup from `/proc/<pid>/cgroup` in both. With systemd support compiled in, `ananicy-cpp` asks `sd_pid_get_cgroup` instead, which answers the same thing except inside a cgroup namespace.
- **The single-instance lock:** `ananicy-cpp` uses the POSIX shared-memory object `/AnanicyCppMutex` and this daemon uses `/AnanicyRsMutex`, so the two can run side by side — as intended — and the object this daemon creates is mode `0600` where the reference uses `0644`. A `--force-remove-semaphore` from one does not release the other.
- **Developer tools:** `ananicy-cpp` builds two extra binaries, `runqslower_cpp` and `netlink_proc_cpp`, which print raw event-source output. They are not installed by its `cmake --install` and `ananicy-rs` does not build them; the equivalent check is `loglevel = trace`, which logs the name and PID of every process a rule matched.


### 5.1 Where matching the reference would mean reproducing a defect

The following are differences from `ananicy-cpp` that are **not** corrected, because
correcting them would mean deliberately reproducing a defect in the reference. They
are recorded here so that "the two daemons differ here" is a decision on the record
rather than an oversight, and so that anyone porting a rule set knows which way the
divergence goes.

- **`oom_score_adj` is signed.** The reference reads `/proc/<pid>/oom_score_adj` into an
  `unsigned` (`process_info.cpp:239-241`), so a process at `-900` is reported as
  `4294966396` in `dump proc` and `dump autogroup`. This daemon reports `-900`. The value is
  diagnostic output that nothing computes on; reproducing the wrap would mean emitting a
  number that is not the process' score. Anyone parsing both daemons' output has to cope with
  the difference — see [`CLI.md`](../CLI.md) § `dump proc` and `dump autogroup` output, which
  documents the shape of both dumps.
- **A type is merged into a rule once, not twice.** The reference merges in both directions
  (`rules.cpp:198-206`), so an explicit `null` in a rule is deleted by the first merge and
  resurrected by the second, after which its `const int&` conversion throws and the worker's
  catch-all applies *nothing at all* from that rule. This daemon merges once, which is what
  merge-patch means: `{"nice": null}` deletes an inherited `nice`, and the rest of the rule
  applies. Both readings are defensible for a rule that deliberately writes a null; only one
  of them also throws.
- **The core-type split uses a floating-point mean.** The reference's is an integer
  (`topology.cpp:95`, `:117`), so for two CPUs of capacity {1, 2} its average is 1, `1 >= 1`,
  and the capacity-1 core is classified *big* — leaving `little-cores` empty and making a rule
  naming it do nothing. This daemon's threshold is 1.5 and puts that core in `little-cores`,
  which is the point of the split. The 1.3× heterogeneity test is unaffected and was
  brute-forced over the integer range to confirm it.
- **A deleted binary's name has no trailing space.** The kernel appends ` (deleted)` to an `exe`
  readlink whose target has been unlinked. The reference strips the filename with
  `substr(0, exe_name_end + 1)` (`process.cpp:230-233`), and the `+ 1` keeps the space that belongs
  to the marker, so `/usr/bin/foo (deleted)` resolves to `"foo "` and no rule matches it. This daemon
  truncates at the index and gets `"foo"`. The reference is the one that fails to match; reproducing
  the space would break rules that work here. The state is reached by an ordinary package upgrade,
  where the new file is unlinked and recreated under a running process — **not** by a NixOS store
  GC, which roots `/proc/<pid>/exe` and so cannot delete a binary that is executing.
- **The `exe` readlink failure heuristic is per-PID.** The reference keeps one global counter
  that latches (`process.cpp:195-196, 224, 236, 243-244`), so five `EACCES` on `/proc/*/exe`
  for *any* processes disables exe-based naming for the whole daemon, permanently. This daemon
  counts per PID in a bounded LRU, so it takes five failures of the *same* process. The two can
  still resolve different names for one process, and therefore match different rules — in the
  reference's favour only where its bug has already fired.
- **An unreadable CPU is "no data", not a distinct value.** The reference reads 0 for a CPU it
  cannot read and treats `0 != reference` as the source differentiating the CPUs
  (`topology.cpp:56-60`), so one offline CPU makes it adopt a higher-priority capacity source
  and classify the machine by it. This daemon treats 0 as absent and keeps looking
  (`topology.rs:212-216, 238-243`), so the split is computed over the CPUs that answered. The
  `big-cores`/`little-cores`/`turbo-cores` aliases can therefore differ on a machine with an
  offline CPU.
- **Cgroup v1/v2 classification prefers the unified hierarchy.** The reference stops at the
  first cgroup mount it recognises (`cgroups.cpp:300-305, 321-323`) and abandons detection
  entirely if that mount is a v1 controller with no `cpu` sibling, so a container exposing one
  such mount silently loses every `cgroup` rule. This daemon keeps scanning
  (`mounts.rs:84-92`) and a later `cgroup2` mount always wins. On a hybrid host the two
  therefore select different hierarchies, and since a rule's cgroup name then resolves to a
  different directory under each, running one after the other leaves the other's cgroups
  behind. Cgroup v2-only and v1-only hosts agree.

### 5.2 Where this daemon is the stricter or the looser one

- **A `#!` script is matched as the script, not as its interpreter.** The reference reads
  `argv[0]`, which for a shebang exec is the interpreter, so `sh /path/script` is `sh` there.
  Here the second argument is consulted as well, and used when the kernel's `comm` names it —
  which is what identifies the shape, and keeps a process that rewrote `argv[0]` resolving to
  `argv[0]` as before. The two daemons differ for every script started through a wrapper, which
  on NixOS is every program: measured on a live daemon, 285 rule applications over 25 minutes
  went to 16 processes named `bash`, each given the `bash` rule instead of its own.
- **A `cpuset` string may contain whitespace.** `CpuSet::parse` trims each token, so
  `"0, 1"` and `" 5"` are accepted; the reference tests the raw token for non-digits and
  rejects both (`cpuset.cpp:224-228, 262-267`). A rule written with a space after the comma
  therefore applies here and is ignored there. The reference also rejects the malformed forms
  both daemons reject (`0-a`, `1-2x`, a leading `-`, `,,`, a leading comma).
- **`check_freq` is parsed strictly, and zero is refused.** The reference uses `std::stoul`,
  which stops at the first bad character, accepts a sign and narrows to `uint32_t`, so
  `-5` becomes `4294967291`, `0x10` becomes `16`, and `4294967296` becomes `0`
  (`config.cpp:129-137`); all three are errors here. `check_freq=0` is accepted by the
  reference and then makes `--manual-scanning` perform a full `/proc` walk in a tight loop; it
  is refused here with an error naming the reason, rather than stored and quietly replaced at
  the point of use.
- **At debug verbosity the applied-rule line is not suppressed.** The reference prints the
  matched rule *instead of* the applied-rule line when the level is debug
  (`worker.cpp:92-96`), so with `log_applied_rule = true` the two daemons emit a different
  number of lines for one rule. This daemon prints the debug match and, when enabled, the
  applied-rule line as well.
- **A failure on one attribute does not cost the rule the rest of them.** The reference's
  `test_errno` returns -1 and its callers test `if (!set_X(…))`, which is false for -1, so a
  refused `sched_setscheduler` is indistinguishable from success and the remaining attributes
  are applied silently. This daemon applies the rest too, and reports the outcome: a total
  failure logs at `error`, a partial one at `warn`, and a rule whose only outcome was a declared
   skip (such as `sched: deadline`) is a debug-level no-op. When several attributes fail, the
   most significant error is reported rather than the first. `sched_setscheduler(SCHED_FIFO, 0)` and
  `(SCHED_FIFO, 200)` both return `EINVAL`, so this was reachable with an ordinary rule — one
  that also named an `ionice` the kernel would have accepted.
- **The initial full `/proc` scan runs at a different point.** `ananicy-cpp` scans and *then*
  subscribes, in both event backends (`process.cpp:30-35` for BPF, `:163-168` for netlink).
  `ananicy-rs` subscribes first and scans concurrently (`monitor.rs:67-78`). The windows are
  inverses of each other, so each daemon misses something the other catches: a process that execs
  between the reference's scan and its subscription is missed there and seen here, possibly twice.
  Scanning first is the more conventional order, but subscribing first is the one that cannot drop
  an event, and a duplicate report is cheaper than a lost one — the worker re-resolves the process
  and applies the same rule again.
### 5.3 Diagnostic and configuration surface

The nine differences below were in the audit's matrix as `DIFF` and in no document, which is the one
way a rewrite can hold a known divergence without anyone reading the contract finding out. Seven were
verified against a built `ananicy-cpp`; the two that could not be say so.

**The configuration environment variables are renamed, and this will bite on migration.** The
reference reads `ANANICY_CPP_CONF` and `ANANICY_CPP_CONFDIR` (`main.cpp:134-136`) and has no
configuration flag of any kind. This daemon reads `ANANICY_RS_CONF` and `ANANICY_RS_CONFDIR`, and
additionally takes `--config` and `--config-dir`. An operator who exports `ANANICY_CPP_CONF` and then
changes which daemon is installed gets **no error and no warning** — the variable is simply not read,
and the daemon falls back to `/etc/ananicy.d`. Verified: with `ANANICY_CPP_CONF` pointing at a file
saying `check_freq = 7`, the reference reports 7 and this daemon reports 15, the value in the system
configuration it fell back to.

- **A flag with no action.** `ananicy-cpp -v` prints `No action requested!` and exits 1
  (`main.cpp:173-176`). `ananicy-rs -v` prints its help and exits 0, matching its own bare-invocation
  behaviour (matrix row 12). Verified. This is the one of the nine where the reference is stricter and
  arguably better: exiting 0 after being handed a flag and told nothing is a shell script's idea of
  success.
- **`--benchmark-count` and `--bpf-min-us` are `u32` here and wider in the reference** — `uint32_t`
  and `uint64_t` respectively (`main.cpp:66-76`). `--benchmark-count 5000000000` is accepted by the
  reference and rejected by this daemon with `number too large to fit in target type`, exit 2.
  Verified for `--benchmark-count`; the `--bpf-min-us` half could not be tested because the
  verification build of the reference has no eBPF support and rejects the flag before parsing it.
  Rejecting the value is the better answer — the reference silently narrows it — but a unit file
  that worked will not start.
- **`--bpf-min-us` does what the reference does, which is nothing — except here it now does
  something.** The reference comments out the check that reads the value (the
  `if (min_us && delta_us <= min_us)` pair in `handle_event()`) and keeps the flag that sets it,
  so a `BPFMinUs` in a working unit file has no effect there. Here it had none either: the
  value was threaded all the way into the program's read-only data and consumed by no
  instruction, which is how a documented flag can be inert without anything failing. The check
  is enabled now, so this daemon honours the flag and the reference does not — a divergence, and
  a deliberate one, since a flag that does nothing is not a compatibility property worth keeping.
  It is a minimum interval between reported events measured against the previous event on the
  same CPU, not a rate, so a large value reads as a daemon that has stopped tuning anything;
  see the flag's entry in [CLI](../CLI.md). Verified by reading both sources rather than by
  running the reference's eBPF build, which is the same limitation as the item above.
- **A configuration file with CRLF line endings.** The kernel is not involved; this is the
  reference's own `trim` stripping `' '` and not `'\r'` (`config.cpp:28-35`), so every value keeps
  the carriage return. The stored value is literally `"true\r"` — visible as `^M` in `Config::show`,
  which prints the raw map (`config.cpp:98-102`) — and `check_rule`'s `== "true"`
  (`config.hpp:24-29`) then fails, so **every `apply_*` flag in the file is silently disabled**.
  Verified through `loglevel`, which takes the same path: `loglevel = debug` produces 22 debug lines
  in the reference, and the same file with CRLF produces 0. This daemon handles CRLF and is unaffected.
  This is the worst of the nine, because a configuration edited on Windows loses every application
  flag and nothing says so.
- **A failed `latency_nice` write.** The reference clears `errno` before its own check and returns
  the error, so `set_latnice` reports success for a call the kernel refused
  (`syscalls.h:126-130`, `priority.cpp:72-76`) and the applied-rule line is logged. This daemon
  reports the error. Narrow — it needs a kernel where the support probe on pid 0 succeeds but a
  specific thread's `sched_setattr` returns `EINVAL`. Not verified; no such kernel here.
- **The X3D driver mode is written later in this daemon.** The reference writes it before the action
  dispatch, so `dump` and `debug` — which only print state — would change a persistent kernel setting
  and return without restoring it. This daemon detects topology before the dispatch but only writes
  after the root and singleton checks (`src/main.rs:144-146`). Not verified; needs X3D hardware.
- **Process names are kept as raw bytes by the reference and lossily decoded here.** A `name_regex`
  is therefore matched against different bytes for a process whose `argv[0]` is not valid UTF-8, since
  this daemon substitutes U+FFFD (`procfs.rs:46`). The reference also reads `/proc/<pid>/cmdline`
  with `std::getline`, which **stops at the first newline**, so an `argv[0]` containing one is
  truncated there and kept whole here. The Rust half is verified — a process with `argv[0]` of
  `name\nwith-newline` reports `cmd` as the full string — and the reference's half is source reading
  (`process_helpers.hpp:10-21`). Decoding lossily is the more robust of the two: a name that cannot
  round-trip is still matched against consistently, whereas raw bytes can make a `name_regex` match
  or miss depending on the encoding the rule file happens to be in.
- **`--reload` creates a missing configuration file here, and does not in the reference.** This daemon writes a
  default configuration as a side effect, then exits 1 for want of a running instance; the reference
  exits 1 and leaves the filesystem alone. Verified
  through `ANANICY_CPP_CONF`, which is how the reference's path is set. A control command that has
  the side effect of creating a file is worth knowing about before a packaging script runs it.

### 5.4 The `name_regex` engine is not PCRE2

`name_regex` was historically matched with PCRE2, built with `PCRE2_UTF` and
`PCRE2_UCP`. It is now matched with [`regexr`](https://crates.io/crates/regexr), a
pure-Rust engine that implements a PCRE-compatible subset. The `name_regex` key
itself, the matching rules, and the answers for every pattern in any shipped rule
set are unchanged; what changed is which patterns are *accepted*, and one class
of escape's *meaning*.

**Kept, deliberately:**

- Lookaround in all four directions, including variable-width lookbehind, which
  the reference rejects. A negative lookahead is the one advanced construct any
  ananicy rule has ever used, and it is why the standard `regex` crate is not
  usable here: it omits lookaround to guarantee linear-time matching, so
  `^bash(?!_script)` is a compile error rather than a rule.
- `$` meaning "end of the name, or just before a final newline", which is PCRE's
  definition and *not* what `regex` or `regex-automata` implement. A rule written
  `^foo$` keeps matching a process whose `argv[0]` is `foo\n…`; see §5.3 for why
  that case is reachable.
- PCRE's leftmost-first alternation priority, so `^(java|javaw)$` resolves the way
  it always has rather than the way a plain DFA would.
- Unanchored search, so a rule can match anywhere in a name, and UTF-8 input.

**Changed, and a rule relying on this needs editing:**

- `\d`, `\w`, `\D`, `\W` and the POSIX classes `[[:digit:]]`, `[[:alpha:]]` and
  their siblings are **ASCII-only** now. Under `PCRE2_UCP` they were
  Unicode-aware, so `\d` matched `٣`. A Unicode property class is Unicode-aware
  under both engines, so port such a rule to `\p{Nd}`, `\p{L}` and so on — those
  spellings work in the reference too. No rule in any ananicy ruleset uses
  either form: the shipped rule set contains no `name_regex` at all.
- A handful of constructs are now refused at load with a logged error instead of
  compiling: atomic groups `(?>…)`, possessive quantifiers (`a++`, `a*+`, `a?+`),
  `\K`, branch reset `(?|…)`, conditionals `(?(1)…)`, the `(*UTF)`/`(*UCP)` verbs
  and `\V`. All are valid PCRE2 and none appears in any ananicy ruleset. A
  refused pattern costs the rule its *regex* matching and nothing else — the rule
  is still registered and still matches by exact name, which is the same
  behaviour an unparseable pattern has always had.

**Gained, as a side effect of leaving PCRE2.** Pattern size and nesting depth are
now bounded. A rule containing `\w{200000,}` or several hundred levels of
grouping is refused rather than stalling start-up or overflowing the stack, and
the release profile's `panic = "abort"` would have made the latter fatal to the
daemon rather than to one rule. A pattern containing a backreference is the only
shape that can run long, and it is searched under a step budget: if the budget is
spent the engine says so and the process is left alone.

Nothing else about the daemon changed. In particular the engine links no system
library, so the release binary no longer has a `libpcre2-8.so.0` dependency and
no packaging recipe needs a PCRE2 development package.


## 6. Compatibility Requirements Kept on Purpose

The following behaviours are *not* differences — `ananicy-rs` reproduces them so
that configuration files and rule sets written for the C++ daemon keep working.
They are part of the contract, not accidents, and each is pinned by a test:

| Behaviour | Test |
| --- | --- |
| A rule line may be followed by a `#` comment, and CRLF files are accepted. | `ananicy-core/tests/rules.rs` |
| A rule is the text between the first `{` and the last `}` of the line. | `ananicy-core/tests/rules.rs` |
| `name_regex` accepts PCRE2 syntax, including lookarounds. See §5.4 for the constructs it no longer accepts. | `ananicy-core/tests/rules.rs`, `tests/worker_rules.rs`, and the corpus in `the_whole_ananicy_name_regex_corpus_still_matches` |
| The configuration key for cgroup application is `apply_cgroup`. | `ananicy-core/tests/config.rs` |
| `loglevel` accepts `critical` and the legacy `fatal` alias, case-insensitively. | `ananicy-core/src/config.rs` |
| Rules are read from `*.rules`, `*.types` and `*.cgroups`; other extensions are ignored. | `ananicy-core/tests/rules.rs` |
| `apply_ioclass` is accepted, reported, and inert: a rule's `ioclass` is gated by `apply_ionice` alone, as in `ananicy-cpp`. | `ananicy-core/tests/worker_rules.rs` |
| One capacity source is chosen for the whole machine, the first that both reports a value and tells two CPUs apart. | `ananicy-platform/tests/topology.rs` |
| `ioclass: "none"` writes nothing: the class is a reading, not a value. | `ananicy-platform/tests/ioprio.rs` |
| An unrecognised `ioclass` is dropped and the rest of the rule still applies. | `ananicy-core/tests/worker_rules.rs` |
| A task counts as realtime by its static priority, not by its policy. | `ananicy-platform/tests/procfs.rs` |
| stdout carries the answer, stderr carries the log, so `dump` output parses. | `tests/cli.rs` |
| `--verbose` is one step more verbose than the configured `loglevel`, clamped at `trace`. | `src/startup.rs` |
| `llc-N` aliases are numbered by ascending CPU id, so `llc-0` is the LLC containing CPU 0. | `ananicy-platform/tests/topology.rs` |
| An X3D single-CCD part is recognised by its die count, so both aliases exist even with no readable L3. | `ananicy-platform/src/x3d.rs` |
| `dump proc`'s `cmd` is the name the rule engine matched on, and `cmdline` is an array of the arguments. | `tests/cli.rs` |
| Nothing to remove is a success; a running daemon's object is left in place. | `tests/cli.rs` |
| An attribute that fails does not prevent the rule's remaining attributes from being applied. | `ananicy-core/tests/worker_rules.rs` |
| Skipping a realtime process' cgroup, or a `cpuset` alias that resolves empty, is not a failure. | `ananicy-core/tests/worker_rules.rs` |
| The `nice` → `cpu.weight` mirror cannot overflow, whatever `nice` a rule carries. | `ananicy-core/tests/worker_rules.rs` |

Two historical leniencies were deliberately *not* reproduced, because accepting
malformed input silently is worse than rejecting it:

- `0-a` is rejected instead of being read as the range `0-0`
  (`ananicy-core/tests/cpuset.rs`).
- Booleans must be spelled `true`; `1`, `yes` and `True` are false
  (`ananicy-core/tests/config.rs`).

## 7. Verified Equivalent

Every row here was checked against `ananicy-cpp` and found to behave the same, so it is *not* a
difference and belongs in no list above. It is recorded because the absence of a row is
indistinguishable from never having looked: this table is the evidence of coverage. A row marked
**EQ** in a previous draft of this file with a note attached is equivalent *except* for the note.

| Capability | `ananicy-cpp` | `ananicy-rs` | Note |
| --- | --- | --- | --- |
  | `--verbose` | one step more verbose, clamped at `trace` | same | the debug-verbosity log line still differs, see §5.2 |
  | `--force-remove-semaphore` on a name that cannot be unlinked | exit 1 + message | exit 1 + message | the name that is not there, and the name a running daemon still holds, diverge — see §5 |
  | IPC object permissions | 0644 (reference) | 0600 |
  | Benchmark spin | `sleep` then break | same |
  | Bare invocation | help, exit 0 | help, exit 0 |
  | stdout: version banner | yes | yes |
  | `--version` | `Version: x` | `Version: x` |
  | `check_freq` default | 60 | 60 |
  | `apply_cgroup` key name | `apply_cgroup` | `apply_cgroup` |
  | `x3d_mode` default | `auto` | `auto` |
  | `x3d_mode` values | `cache`/`frequency` | same |
  | `apply_ioclass` | inert | inert |
  | Rule extensions | `.rules`/`.types`/`.cgroups` | same |
  | `name_regex` engine | PCRE2 | `regexr`, PCRE-compatible subset (§5.4) |
  | CRLF rule files | handled | handled |
  | Exact vs regex precedence | exact first | exact first |
  | Type inheritance | single merge | single merge | but see §5.1 |
  | Rule search order | name → type → cgroup | same |
  | `cgroup_rules` module | — | deleted (dead code) |
  | `CPUQuota` write order | quota then period | period then quota; on `EINVAL`, intended quota then period (never `-1`) |
  | `CPUQuota` source | same | same |
  | Realtime detection | `sched_getattr.sched_priority > 0` | same |
  | Unknown `ioclass` | logged, rule continues | `Skipped`, rule continues |
  | `ioclass: "none"` | no write | no write |
  | `latency_nice` fallback | falls back to `nice` | same |
  | Non-sandboxable errno | `test_errno` → −1 → treated as success | partial failure, rest of the rule applied | see §5.2 |
  | Empty alias means skip | yes | yes |
  | `.bpf.c` program | — | no longer byte-identical: the `min_us` check is enabled (§5.3) |
  | Perf buffer pages | 64 | 64 |
  | BPF `min_us` | inert (commented out) | honoured (§5.3) |
  | Lost-event callback | stderr | stderr |
  | `dump rules/types/cgroups` payload | raw / merged | same |
  | Event-source debug tools | opt-in samples only | not provided |
  | `sched_getscheduler` | not used | removed |
  | 1.3× big.LITTLE threshold | `f64` compare | `f64` compare | brute-forced over 400 000 pairs |
  | Homogeneous → `little-cores` | `""` | `""` |
  | `llc-N` id order | ascending CPU | ascending CPU | see §6 |
  | `parse_size_string` | K/M/G | K/M/G, shared |
  | X3D single-CCD alias | `0-(N-1)` always | all enumerated cores | see §6 |
  | `create_cgroup` idempotence | yes | yes |
  | `cgroup.subtree_control` | `+cpu` | `+cpu` |
  | `cgroup.procs` vs `tasks` | correct per version | same |
  | Realtime cgroup target | hierarchy root | root move intentionally absent; rule cgroup skipped for realtime tasks |
  | Kernel-thread detection | computed, unused | absent (`dump proc` includes kernel threads) |
  | No cgroup hierarchy | starts anyway | starts anyway | — |
  | Panic backtrace | custom handler | panic hook |
  | Fuzz targets | 3 | 3 |
  | `sd_notify(Ready)` | subprocess | crate |
  | BPF test coverage | none | unit tests in `ananicy-bpf` (run under `nix develop`) |
  | `netlink` `SO_RCVBUF` | default | 8 MiB requested, WARN on refusal |
  | `monitor::restore_x3d` tested | n/a | no |
  | Netlink ENOBUFS recovery | n/a | untested |
  | `panic = "abort"` profile | — | release only |
  | `-nice` overflow | no counterpart | saturates at the clamp | see §6 |
  | `dump autogroup` | populated | populated | see CLI.md |

## 8. Capabilities `ananicy-rs` Adds

Behaviours this daemon has that the reference does not. Most are strict improvements; the two that
trade something away say so. None changes what an existing configuration or rule set does, which is
the test each was held to.

| Capability | `ananicy-cpp` | `ananicy-rs` |
| --- | --- | --- |
  | Rule cache | none | 5000-entry LRU |
  | Log level reload | no | yes, on SIGUSR1 |
  | Config key set | 15 keys | 18 keys (adds `apply_ioclass`, `apply_cpu_weight_from_nice`, `check_disks_schedulers`) |
  | `apply_*` gating | 5 flags wired | 7 flags wired |
  | `cgroup` name `..` | accepted | rejected |
  | Nested cgroup names | cannot create | `create_dir_all` |
  | Cgroup name matching | exact only | exact + path |
  | `CPUWeight` | absent | `CgroupSettings` |
  | `sched: deadline` fallback | n/a | `warn!` |
  | `latnice` support probe | on load | on load and reload |
  | `set_oom_score_adjust` result | unchecked | checked |
  | `nice` → `cpu.weight` | absent | gated by `apply_cpu_weight_from_nice` |
  | `cpuset` alias set | 11 | 12 (adds `all`) |
  | `move_pid` start-time guard | absent | present |
  | `move_pid` TGID resolution | absent | present |
  | `dump` JSON ordering | `unordered_map` | sorted |
  | `libbpf` print callback | n/a | wired to `--verbose` |
  | `get_node_id` on bad input | `std::terminate` | 0 |
  | X3D restore on exit | on listener failure | on every exit path |
  | `init_cgroups()` | called | called, and retried |
  | cgroup detection cache | `static optional` | `RwLock<Option<…>>` |
  | Cgroup re-detection reachable | n/a | yes |
  | `check_disks_schedulers` | absent | restored |
  | `SIGUSR1` | absent | reload |
  | `Delegate=yes` in the unit | absent | present |
  | `flake.nix` | absent | present |
  | `.foo-wrapped` config support | absent | present |
  | `apply_cpu_weight_from_nice` | absent | gates the mirror |
  | `deadline` scheduler availability | n/a | falls back with a warning |

Two of the rows above interact with realtime handling: the `nice` → `cpu.weight` mirror is
skipped for realtime tasks on cgroup v2 (independently of `apply_cpu_weight_from_nice`),
and realtime status is re-checked after `sched` is applied, before the mirror and `cgroup`
decisions, so a rule that makes a CFS task realtime skips both in that event. The
re-check goes beyond the reference's pre-application sample; see §5.

## 9. Capabilities `ananicy-cpp` Has and This Daemon Does Not

The one row in the other direction, recorded for completeness. It is a build
option and does not affect a running daemon.

| Capability | `ananicy-cpp` | `ananicy-rs` |
| --- | --- | --- |
  | `crt-static` profile | — | not provided |

