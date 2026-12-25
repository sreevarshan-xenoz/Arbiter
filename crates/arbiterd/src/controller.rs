//! The control loop's per-tick brain (plan, "Control loop"):
//! collect -> classify -> rules -> clamp(safety rails) -> hysteresis/cooldown -> actuate -> log.
//! `tick` takes the time as an argument and the levers as a trait object, so whole sessions are
//! replayable in tests with no clock, hypervisor or Windows guest.

use crate::levers::Levers;
use arbiter_policy::{
    classify, Allocation, GovDecision, Governor, HoldReason, Limits, LoadClass, Profile, Snapshot,
};
use serde::Serialize;
use std::collections::VecDeque;

/// Agent reports older than this are treated as "no data" (fail safe: hold).
pub const STALE_GUEST_MS: u64 = 5000;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "outcome", content = "detail", rename_all = "snake_case")]
pub enum Outcome {
    Applied(Allocation),
    Hold(HoldReason),
    LeverError(String),
}

#[derive(Debug, Clone, Serialize)]
pub struct Decision {
    pub t_ms: u64,
    pub host_class: LoadClass,
    pub guest_class: Option<LoadClass>,
    pub rule: Option<String>,
    pub target: Option<Allocation>,
    pub current: Allocation,
    #[serde(flatten)]
    pub outcome: Outcome,
}

impl Decision {
    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|e| format!("{{\"log_error\":\"{e}\"}}"))
    }
}

pub struct Controller {
    profile: Profile,
    limits: Limits,
    governor: Governor,
    current: Allocation,
    locked: bool,
    /// Physical cores (each a list of its logical CPUs) in the order Windows takes them
    /// (see `topology`); the host gets the rest.
    core_order: Vec<Vec<u32>>,
    /// (time, balloon MiB) readings back to the one just before the latest agent report.
    balloon: VecDeque<(u64, u64)>,
}

impl Controller {
    /// `core_order` has one entry per physical core (`limits.total_cores` entries).
    pub fn new(
        profile: Profile,
        limits: Limits,
        governor: Governor,
        initial: Allocation,
        core_order: Vec<Vec<u32>>,
    ) -> Self {
        debug_assert_eq!(core_order.len(), limits.total_cores as usize);
        Self {
            profile,
            limits,
            governor,
            current: initial,
            locked: false,
            core_order,
            balloon: VecDeque::new(),
        }
    }

    #[allow(dead_code)] // driven by the dashboard "lock" button (v2)
    pub fn set_lock(&mut self, locked: bool) {
        self.locked = locked;
    }

    #[allow(dead_code)] // read by the dashboard state push (v1)
    pub fn current(&self) -> Allocation {
        self.current
    }

    pub fn tick(&mut self, now_ms: u64, snap: &Snapshot, levers: &mut dyn Levers) -> Decision {
        let host_class = classify(&snap.host);
        let mut d = Decision {
            t_ms: now_ms,
            host_class,
            guest_class: None,
            rule: None,
            target: None,
            current: self.current,
            outcome: Outcome::Hold(HoldReason::NoGuestData),
        };

        let guest = match &snap.guest {
            Some(g) if snap.guest_age_ms <= STALE_GUEST_MS => g,
            _ => return d, // no/stale agent data: never guess, never move anything
        };
        let guest_class = classify(guest);
        d.guest_class = Some(guest_class);

        if self.locked {
            d.outcome = Outcome::Hold(HoldReason::Locked);
            return d;
        }

        let ballooned = match levers.guest_balloon_mb() {
            Ok(mb) => self.balloon_at_report(now_ms, snap.guest_age_ms, mb),
            Err(e) => {
                // Without it the guest's real usage is unknown: never guess, move nothing.
                d.outcome = Outcome::LeverError(format!("read balloon: {e}"));
                return d;
            }
        };
        let in_use_mb = guest.mem_used_mb.saturating_sub(ballooned);

        let (want, rule) =
            self.profile
                .decide(snap, host_class, guest_class, self.current, &self.limits);
        let target = arbiter_policy::clamp(want, &self.limits, in_use_mb);
        d.rule = rule;
        d.target = Some(target);

        match self.governor.step(now_ms, self.current, target) {
            GovDecision::Hold(r) => d.outcome = Outcome::Hold(r),
            GovDecision::Apply(next) => {
                // Re-clamp the intermediate step: a RAM step must still respect in-use + headroom.
                // This safety floor is deliberately allowed to override the governor's step cap:
                // a guest that actually needs more RAM must get it before it OOMs.
                let next = arbiter_policy::clamp(next, &self.limits, in_use_mb);
                let before = self.current;
                let result = self.actuate(next, levers);
                // A partly failed move (cores moved, RAM lever failed) still changed the machine,
                // so it starts the cooldown too; a move that changed nothing may retry at once.
                if self.current != before {
                    self.governor.commit(now_ms);
                }
                d.outcome = match result {
                    Ok(()) => Outcome::Applied(next),
                    Err(e) => Outcome::LeverError(e),
                };
            }
        }
        d
    }

    /// How much of the guest's reported "used" memory was balloon when the report was taken.
    /// The report is slightly older than the reading, so take the lowest reading from just before
    /// the report until now: while the balloon inflates, subtracting the newer, larger value would
    /// understate real usage and let RAM shrink too far.
    fn balloon_at_report(&mut self, now_ms: u64, report_age_ms: u64, balloon_mb: u64) -> u64 {
        self.balloon.push_back((now_ms, balloon_mb));
        let reported_at = now_ms.saturating_sub(report_age_ms);
        while self.balloon.get(1).is_some_and(|&(t, _)| t <= reported_at) {
            self.balloon.pop_front();
        }
        self.balloon.iter().map(|&(_, mb)| mb).min().unwrap_or(0)
    }

    /// Split `core_order` into (guest, host) logical-CPU sets, each sorted.
    fn split(&self, guest_cores: u32) -> (Vec<u32>, Vec<u32>) {
        let n = (guest_cores as usize).min(self.core_order.len());
        let (mut g, mut h): (Vec<u32>, Vec<u32>) =
            (self.core_order[..n].concat(), self.core_order[n..].concat());
        g.sort_unstable();
        h.sort_unstable();
        (g, h)
    }

    /// Apply `next` lever by lever, committing each to `self.current` only once it took effect,
    /// so the believed state always matches what the hypervisor was actually told.
    fn actuate(&mut self, next: Allocation, levers: &mut dyn Levers) -> Result<(), String> {
        if next.guest_cores != self.current.guest_cores {
            let (guest, host) = self.split(next.guest_cores);
            // With two separate levers there is a brief window after the pin and before the fence
            // where the guest may run on cores the host is still allowed to use. The rollback below
            // covers failure; eliminating the window entirely needs pause-vCPUs in the backend.
            levers.pin_guest_vcpus(&guest)?;
            if let Err(e) = levers.fence_host_cores(&host) {
                // Don't leave Windows on cores the host is still allowed to use: undo the pin.
                let (old_guest, _) = self.split(self.current.guest_cores);
                return Err(match levers.pin_guest_vcpus(&old_guest) {
                    Ok(()) => format!("fence host: {e} (vCPU pin rolled back)"),
                    Err(e2) => format!("fence host: {e}; rollback of vCPU pin also failed: {e2}"),
                });
            }
            self.current.guest_cores = next.guest_cores;
            self.current.host_cores = next.host_cores;
        }
        if next.guest_ram_mb != self.current.guest_ram_mb {
            levers.set_guest_memory_mb(next.guest_ram_mb)?;
            self.current.guest_ram_mb = next.guest_ram_mb;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::levers::MockLevers;
    use arbiter_policy::SideSignals;

    /// Fixed numbers so these tests don't move when the shipped profile is tuned.
    const TEST_PROFILE: &str = r#"
name = "test"
[default]
guest_cores = 4
guest_ram_mb = 8192
[[rule]]
name = "windows build"
guest_foreground_in = ["devenv.exe", "msbuild.exe"]
guest_cpu_above = 70.0
[rule.then]
guest_cores = 6
guest_ram_mb = 12288
"#;

    fn controller() -> Controller {
        let p = Profile::from_toml(TEST_PROFILE).unwrap();
        let limits = Limits::new(8, 32768, 16384);
        let init = Allocation {
            guest_cores: 4,
            host_cores: 4,
            guest_ram_mb: 8192,
        };
        // No-SMT layout: guest takes 7, 6, 5, ... so the sets read as plain ranges.
        let order = (0..8).rev().map(|c| vec![c]).collect();
        Controller::new(p, limits, Governor::default(), init, order)
    }
    fn snap(fg: Option<&str>, cpu: f32, mem_used: u64) -> Snapshot {
        Snapshot {
            host: SideSignals::default(),
            guest: Some(SideSignals {
                foreground: fg.map(Into::into),
                cpu_percent: cpu,
                mem_used_mb: mem_used,
                ..Default::default()
            }),
            guest_age_ms: 100,
        }
    }
    fn building() -> Snapshot {
        snap(Some("devenv.exe"), 90.0, 6000)
    }
    fn quiet() -> Snapshot {
        snap(None, 3.0, 6000)
    }

    #[test]
    fn visual_studio_build_moves_cores_then_reverts() {
        let (mut c, mut l) = (controller(), MockLevers::default());
        let d = c.tick(0, &building(), &mut l);
        assert_eq!(d.rule.as_deref(), Some("windows build"));
        assert!(matches!(d.outcome, Outcome::Applied(a) if a.guest_cores == 6));
        assert_eq!(l.pins.last().unwrap(), &vec![2, 3, 4, 5, 6, 7]);
        assert_eq!(l.fences.last().unwrap(), &vec![0, 1]);
        assert_eq!(l.mem.last(), Some(&12288));

        assert_eq!(
            c.tick(1000, &quiet(), &mut l).outcome,
            Outcome::Hold(HoldReason::Cooldown)
        );
        let d = c.tick(3000, &quiet(), &mut l);
        assert!(
            matches!(d.outcome, Outcome::Applied(a) if a.guest_cores == 4 && a.guest_ram_mb == 8192)
        );
        assert_eq!(c.current().guest_cores, 4);
    }

    #[test]
    fn oscillating_load_does_not_flap() {
        let (mut c, mut l) = (controller(), MockLevers::default());
        let mut applied_at = Vec::new();
        for t in 0..60u64 {
            let s = if t % 2 == 0 { building() } else { quiet() };
            if matches!(c.tick(t * 1000, &s, &mut l).outcome, Outcome::Applied(_)) {
                applied_at.push(t * 1000);
            }
        }
        assert!(
            applied_at.len() <= 20,
            "60 s of 1 Hz oscillation caused {} changes",
            applied_at.len()
        );
        assert!(
            applied_at.windows(2).all(|w| w[1] - w[0] >= 3000),
            "cooldown violated: {applied_at:?}"
        );
    }

    #[test]
    fn no_agent_data_holds_and_touches_nothing() {
        let (mut c, mut l) = (controller(), MockLevers::default());
        let none = Snapshot::default();
        assert_eq!(
            c.tick(0, &none, &mut l).outcome,
            Outcome::Hold(HoldReason::NoGuestData)
        );
        let mut stale = building();
        stale.guest_age_ms = STALE_GUEST_MS + 1;
        assert_eq!(
            c.tick(1000, &stale, &mut l).outcome,
            Outcome::Hold(HoldReason::NoGuestData)
        );
        assert!(l.pins.is_empty() && l.mem.is_empty());
    }

    #[test]
    fn lock_freezes_allocation() {
        let (mut c, mut l) = (controller(), MockLevers::default());
        c.set_lock(true);
        assert_eq!(
            c.tick(0, &building(), &mut l).outcome,
            Outcome::Hold(HoldReason::Locked)
        );
        assert!(l.pins.is_empty());
    }

    #[test]
    fn ram_never_shrinks_below_in_use_plus_headroom() {
        let (mut c, mut l) = (controller(), MockLevers::default());
        // default wants 8192 MiB but Windows is using 9000 -> floor is 10536
        let d = c.tick(0, &snap(None, 30.0, 9000), &mut l);
        assert!(matches!(d.outcome, Outcome::Applied(a) if a.guest_ram_mb == 10536));
    }

    #[test]
    fn lever_failure_keeps_old_state_and_reports() {
        let (mut c, mut l) = (
            controller(),
            MockLevers {
                fail: true,
                ..Default::default()
            },
        );
        let d = c.tick(0, &building(), &mut l);
        assert!(matches!(d.outcome, Outcome::LeverError(_)));
        assert_eq!(c.current().guest_cores, 4);
    }

    #[test]
    fn failed_actuation_does_not_burn_the_cooldown() {
        let (mut c, mut l) = (
            controller(),
            MockLevers {
                fail: true,
                ..Default::default()
            },
        );
        assert!(matches!(
            c.tick(0, &building(), &mut l).outcome,
            Outcome::LeverError(_)
        ));
        l.fail = false;
        let d = c.tick(1000, &building(), &mut l);
        assert!(
            matches!(d.outcome, Outcome::Applied(_)),
            "a recoverable lever failure must not freeze the allocation: {d:?}"
        );
    }

    #[test]
    fn failed_fence_rolls_back_the_pin() {
        let (mut c, mut l) = (
            controller(),
            MockLevers {
                fail_fence: true,
                ..Default::default()
            },
        );
        let d = c.tick(0, &building(), &mut l);
        assert!(matches!(&d.outcome, Outcome::LeverError(e) if e.contains("rolled back")));
        // pinned to the new set, then back to the old one; RAM never touched
        assert_eq!(l.pins, vec![vec![2, 3, 4, 5, 6, 7], vec![4, 5, 6, 7]]);
        assert!(l.mem.is_empty());
        assert_eq!(c.current().guest_cores, 4);
    }

    #[test]
    fn failed_ram_change_still_records_the_core_change() {
        let (mut c, mut l) = (
            controller(),
            MockLevers {
                fail_mem: true,
                ..Default::default()
            },
        );
        let d = c.tick(0, &building(), &mut l);
        assert!(matches!(d.outcome, Outcome::LeverError(_)));
        // cores really moved, so the controller must believe they did
        assert_eq!(c.current().guest_cores, 6);
        assert_eq!(c.current().guest_ram_mb, 8192);
    }

    #[test]
    fn smt_siblings_never_split_between_host_and_guest() {
        let p = Profile::from_toml(TEST_PROFILE).unwrap();
        let init = Allocation {
            guest_cores: 1,
            host_cores: 3,
            guest_ram_mb: 8192,
        };
        // 4 physical cores, siblings (0,4) (1,5) (2,6) (3,7)
        let order =
            crate::topology::guest_core_order((0..8).map(|c| vec![c % 4, c % 4 + 4]).collect());
        let mut c = Controller::new(
            p,
            Limits::new(4, 32768, 16384),
            Governor::default(),
            init,
            order,
        );
        let mut l = MockLevers::default();
        c.tick(0, &snap(None, 30.0, 1000), &mut l); // default wants 4, rails allow 2 physical cores
        assert_eq!(l.pins.last().unwrap(), &vec![2, 3, 6, 7]);
        assert_eq!(l.fences.last().unwrap(), &vec![0, 1, 4, 5]);
    }

    #[test]
    fn decision_serialises_to_one_json_line() {
        let (mut c, mut l) = (controller(), MockLevers::default());
        let line = c.tick(0, &building(), &mut l).to_json_line();
        assert!(
            !line.contains('\n')
                && line.contains("\"outcome\":\"applied\"")
                && line.contains("windows build"),
            "{line}"
        );
    }

    #[test]
    fn partly_failed_moves_respect_the_cooldown() {
        let (mut c, mut l) = (
            controller(),
            MockLevers {
                fail_mem: true,
                ..Default::default()
            },
        );
        let mut moved_at = Vec::new();
        for t in 0..20u64 {
            let s = if t % 2 == 0 { building() } else { quiet() };
            let pins = l.pins.len();
            c.tick(t * 1000, &s, &mut l);
            if l.pins.len() > pins {
                moved_at.push(t * 1000);
            }
        }
        assert!(moved_at.len() > 1);
        assert!(
            moved_at.windows(2).all(|w| w[1] - w[0] >= 3000),
            "a failing RAM lever must not let cores flap: {moved_at:?}"
        );
    }

    #[test]
    fn balloon_pages_are_not_mistaken_for_guest_usage() {
        // Windows really uses 4000 MiB throughout; the balloon's pages show up on top of that.
        let (mut c, mut l) = (controller(), MockLevers::default());
        l.balloon_mb = 16384 - c.current().guest_ram_mb;
        for t in 0..60u64 {
            // The report was taken just before this tick, so it still sees the old balloon size.
            let used = 4000 + l.balloon_mb;
            c.tick(t * 1000, &snap(None, 30.0, used), &mut l);
            l.balloon_mb = 16384 - c.current().guest_ram_mb;
        }
        assert!(l.mem.is_empty(), "RAM must stay put: {:?}", l.mem);

        // A build grows RAM once, and the end of the build shrinks it once.
        for t in 60..120u64 {
            let used = 4000 + l.balloon_mb;
            let s = if t < 90 {
                snap(Some("devenv.exe"), 90.0, used)
            } else {
                snap(None, 30.0, used)
            };
            c.tick(t * 1000, &s, &mut l);
            l.balloon_mb = 16384 - c.current().guest_ram_mb;
        }
        assert_eq!(l.mem, vec![12288, 8192]);
    }

    #[test]
    fn report_older_than_the_balloon_change_does_not_understate_usage() {
        let (mut c, mut l) = (controller(), MockLevers::default());
        // Balloon at 1000 MiB, Windows really uses 9000: floor is 10536.
        l.balloon_mb = 1000;
        let mut s = snap(None, 30.0, 10000);
        c.tick(0, &s, &mut l);
        assert_eq!(c.current().guest_ram_mb, 10536);
        // The balloon has inflated since, but the report still dates from before that.
        l.balloon_mb = 5848;
        s.guest_age_ms = 3900;
        let d = c.tick(4000, &s, &mut l);
        assert_eq!(d.target.unwrap().guest_ram_mb, 10536);
    }

    #[test]
    fn unreadable_balloon_moves_nothing() {
        let (mut c, mut l) = (
            controller(),
            MockLevers {
                fail_balloon: true,
                ..Default::default()
            },
        );
        let d = c.tick(0, &building(), &mut l);
        assert!(matches!(&d.outcome, Outcome::LeverError(e) if e.contains("balloon")));
        assert!(l.pins.is_empty() && l.mem.is_empty());
    }
}
