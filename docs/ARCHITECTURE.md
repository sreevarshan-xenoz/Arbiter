# Architecture

```
Linux host                                   Windows guest
┌────────────────────────────┐               ┌────────────────────────┐
│ dashboard (web UI)         │               │ Windows apps           │
│ arbiterd  ── policy ──┐    │  virtio-serial│ arbiter-agent (logon)  │
│   collector → actuator│◄───┼──JSON, 1 s───►│  foreground/proc/load  │
│ levers: libvirt, cgroup│   │               │ virtual HW: vCPU/RAM/GPU│
│ arbiter-shell ◄────────┼───┼─RDP RemoteApp─►│ RemoteApp + share      │
└────────────────────────────┘               └────────────────────────┘
        KVM/QEMU (job 1) — arbiter-probe picks the GPU tier at setup
```

## Components
- **arbiter-probe** – reads CPU flags, `/sys/kernel/iommu_groups`, PCI GPUs, `sriov_totalvfs`, RAM; `decide_tier()` is pure and unit-tested; later generates the libvirt domain XML.
- **arbiterd** – tokio daemon. Talks to the hypervisor *only* through libvirt (so a Xen backend is possible later). Levers sit behind the `Levers` trait (`MockLevers` for tests).
- **arbiter-policy** – `Allocation`, `Limits`, `clamp()` safety rails. Rules (v1) → hysteresis/cooldown (v2) → ML predictor (v3) sit in front of `clamp`, which always has the last word.
- **arbiter-agent** – runs in the logged-in user's session (not a service: session 0 can't see the user's foreground window or input); reports foreground app, CPU, RAM in use and input idle time every 1 s. GPU use and the process list are not collected yet. Never changes allocation itself, executes nothing it receives. [ADR 0007](decisions/0007-agent-in-user-session.md).
- **arbiter-proto** – shared message types; u32 big-endian length + JSON; 64 KiB frame cap; range validation.
- **arbiter-shell** – FreeRDP RemoteApp windows, clipboard, shared folder, `.desktop` launcher entries, `arbiter run --windows <cmd>`.

## Control loop (every tick, default 1 s)
1. gather host metrics + latest agent report → 2. classify each side (idle / interactive / batch / GPU-heavy) →
3. match active profile rules (v3: ask predictor for next 30 s) → 4. compute target allocation →
5. apply only if beyond hysteresis band and cooldown elapsed, smallest change first → 6. log decision, push to dashboard.

## Control loop implementation (`arbiterd`, first cut)
`Controller::tick(now_ms, &Snapshot, &mut dyn Levers) -> Decision` is the whole loop body; time and levers are injected, so a full
session replays in a unit test with no clock, hypervisor or Windows guest.

| Step | Where | Notes |
|---|---|---|
| collect | `arbiterd::collector` | host: `/proc/stat` minus guest-vCPU time, `/proc/meminfo`, named workloads from `/proc/*/comm`; guest: latest report from `arbiterd::channel` (`--agent-socket`), age recomputed every tick |
| classify | `arbiter_policy::classify` | idle / interactive / batch / gpu-heavy per side |
| rules | `arbiter_policy::rules` | TOML profile, first match wins, conditions AND-ed, unknown keys rejected |
| safety rails | `arbiter_policy::clamp` | applied to the target **and** to each intermediate step; guest cores also capped at the VM's vCPU count; `Limits::validate` refuses machines where the rails can't hold |
| hysteresis | `arbiter_policy::governor` | band, 3 s cooldown, per-tick step caps; moves only the lever outside its band |
| actuate | `arbiterd::levers::Levers` | guest takes whole physical cores (SMT siblings together, CPU 0 last; `arbiterd::topology`), host is fenced to the rest, then guest RAM; each lever commits to the believed state only once it took effect, a failed fence rolls back the pin; `LogLevers` (dry-run) until the libvirt actuator exists |
| log | `Decision::to_json_line` | one JSON line per tick on stdout |

Fail-safe behaviour: no agent data, or a report older than 5 s → **hold** (never guess); manual lock → hold; a lever error is logged and
the believed state only includes the levers that actually took effect. `cargo run -p arbiterd -- --ticks 3` shows it running (it holds: no `--agent-socket`, so no guest data).

## Levers
| Lever | Mechanism | Note |
|---|---|---|
| Which cores Windows uses | `virDomainPinVcpuFlags` (live) | vCPU *count* is fixed at boot |
| CPU time | cgroup v2 `cpu.weight` / `cpu.max` | |
| Fence host tasks | cpuset on `user.slice`/`machine.slice` | |
| RAM, no GPU | virtio-balloon (`setmem --live`) | needs Blnsvr service in guest |
| RAM, GPU passed through | virtio-mem + `viomem` | balloon is disabled by VFIO; Windows driver young |
| GPU ownership (v3) | hostdev hot-unplug/re-attach | fallback: switch on VM suspend/shutdown |

## Safety rails (enforced in `arbiter_policy::clamp`)
Counted in physical cores ([ADR 0006](decisions/0006-core-placement.md)): Linux ≥ 2 cores, Windows ≥ 2 logical CPUs and ≤ the cores its vCPUs need; guest RAM ≥ in-use + 1.5 GB and ≤ VM max (in-use = what Windows reports minus the pages the balloon holds, see [ADR 0003](decisions/0003-cpu-and-ram-levers.md)); GPU handoff only if loser has no GPU clients; manual lock overrides everything.

## Protocol (v1)
`AgentMessage::{Hello, Report}` / `HostMessage::{Welcome, Ack}`. Changing the schema bumps `PROTOCOL_VERSION`; agent and daemon are built against mocks so they can progress independently.

### Host end (`arbiterd::channel`)
QEMU exposes the guest's virtio-serial port as a unix socket; arbiterd connects as a client (`--agent-socket PATH`) on its own
thread and reconnects with backoff (0.5 s → 10 s). Domain XML:
```xml
<channel type='unix'>
  <source mode='bind' path='/run/arbiter/agent.sock'/>
  <target type='virtio' name='org.arbiter.agent.0'/>
</channel>
```
Per connection (`Session`): wrong protocol version drops the connection; reports before `Hello` are ignored (not published, not
acked); a repeated `Hello` re-handshakes; every `Report` is range-validated; more than 10 messages/s drops the connection. Any error ends the session; the last report then ages past 5 s and the controller
holds. Accepted reports become `SideSignals` only; nothing from Windows is executed.

### Agent end (`arbiter-agent`)
Opens `\\.\Global\org.arbiter.agent.0` with overlapped I/O (a blocking read on a synchronous handle would also block writes),
says `Hello`, then sends a `Report` every second and reads replies with a timeout until the next tick. It re-sends `Hello` every
3 s until welcomed, and again when the host has been silent for 5 s (arbiterd restarted or joined mid-stream). A port error closes
it; it reopens after 2 s.

**Known limit:** virtio-serial has no message boundaries of its own. If the agent dies mid-frame, the host sees a corrupt length and
drops the session, and the byte stream can stay misaligned until the agent reopens the port. Re-`Hello` recovers a host restart,
not a torn frame; a resync marker would need protocol v2. Watch for it on a real VM before adding one.
