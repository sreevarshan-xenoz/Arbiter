//! Hardware probe: decides which support tier (0-3) this machine can run.
//! `decide_tier` is pure so every hardware shape can be unit-tested.

use serde::Serialize;
use std::{fs, path::Path};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum Tier {
    /// No hardware virtualization: Arbiter cannot run.
    Unsupported,
    /// Virtual display only.
    T0,
    /// Intel iGPU SR-IOV slice.
    T1,
    /// dGPU passthrough (iGPU keeps the Linux desktop).
    T2,
    /// Single GPU with IOMMU: switches between OSes.
    T3,
}

#[derive(Debug, Clone, Serialize)]
pub struct Gpu {
    pub pci_addr: String,
    pub vendor_id: u16,
    pub is_integrated_intel: bool,
    /// Graphics built into an AMD CPU (APU).
    pub is_integrated_amd: bool,
    pub sriov_totalvfs: u32,
    /// Some Intel iGPU SR-IOV drivers report `sriov_totalvfs = 0` even when VFs work, so
    /// capability is also inferred from `sriov_numvfs` and enumerated VF functions.
    pub sriov_capable: bool,
    pub iommu_group: Option<u32>,
    /// True when the GPU is the only non-bridge VGA/3D function (plus its audio) in its group.
    pub group_isolated: bool,
}

impl Gpu {
    pub fn is_integrated(&self) -> bool {
        self.is_integrated_intel || self.is_integrated_amd
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Hardware {
    pub cpu_virt: bool,
    pub iommu_enabled: bool,
    pub cores: usize,
    pub ram_mb: u64,
    pub gpus: Vec<Gpu>,
}

#[derive(Debug, Serialize)]
pub struct Verdict {
    pub tier: Tier,
    pub reasons: Vec<String>,
}

pub fn decide_tier(hw: &Hardware) -> Verdict {
    let mut reasons = Vec::new();
    if !hw.cpu_virt {
        reasons.push("CPU virtualization (VT-x/AMD-V) not available or disabled in BIOS".into());
        return Verdict {
            tier: Tier::Unsupported,
            reasons,
        };
    }
    reasons.push("CPU virtualization present".into());
    if hw.ram_mb < 15_000 {
        reasons.push(format!(
            "{} MB RAM: below the 16 GB recommended minimum (works but tight)",
            hw.ram_mb
        ));
    }
    let igpu_sriov = hw
        .gpus
        .iter()
        .any(|g| g.is_integrated_intel && g.sriov_capable);
    let dgpu: Vec<&Gpu> = hw
        .gpus
        .iter()
        .filter(|g| !g.is_integrated() && g.group_isolated)
        .collect();
    let has_igpu = hw.gpus.iter().any(Gpu::is_integrated);

    let mut tier = Tier::T0;
    if hw.iommu_enabled && igpu_sriov {
        tier = Tier::T1;
        reasons.push("Intel iGPU exposes SR-IOV virtual functions".into());
    }
    if hw.iommu_enabled && !dgpu.is_empty() {
        if has_igpu || hw.gpus.len() > 1 {
            tier = Tier::T2;
            reasons.push(
                "discrete GPU is isolated in its own IOMMU group and another GPU drives Linux"
                    .into(),
            );
        } else {
            tier = Tier::T3;
            reasons.push("only one GPU, isolated in its IOMMU group: switching mode".into());
        }
    } else if !hw.iommu_enabled {
        reasons.push(
            "IOMMU not enabled (intel_iommu=on / amd_iommu=on): GPU tiers unavailable".into(),
        );
    }
    Verdict { tier, reasons }
}

// ---------- Linux sysfs collection ----------

pub fn collect(sys: &Path, proc_cpuinfo: &Path, proc_meminfo: &Path) -> Hardware {
    let cpuinfo = fs::read_to_string(proc_cpuinfo).unwrap_or_default();
    let cpu_virt = cpuinfo
        .lines()
        .any(|l| l.starts_with("flags") && (l.contains(" vmx") || l.contains(" svm")));
    let cores = cpuinfo
        .lines()
        .filter(|l| l.starts_with("processor"))
        .count();
    let ram_mb = fs::read_to_string(proc_meminfo)
        .ok()
        .and_then(|m| {
            m.lines()
                .find(|l| l.starts_with("MemTotal:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
        })
        .map(|kb| kb / 1024)
        .unwrap_or(0);
    let groups = sys.join("kernel/iommu_groups");
    let iommu_enabled = fs::read_dir(&groups)
        .map(|d| d.count() > 0)
        .unwrap_or(false);

    let mut gpus = Vec::new();
    if let Ok(dir) = fs::read_dir(sys.join("bus/pci/devices")) {
        for e in dir.flatten() {
            let p = e.path();
            let class = read_hex(&p.join("class")).unwrap_or(0);
            // 0x0300xx VGA, 0x0302xx 3D controller
            if class >> 8 != 0x0300 && class >> 8 != 0x0302 {
                continue;
            }
            // An SR-IOV virtual function is a slice of a GPU already listed, not another GPU.
            if fs::symlink_metadata(p.join("physfn")).is_ok() {
                continue;
            }
            let addr = e.file_name().to_string_lossy().into_owned();
            let vendor_id = read_hex(&p.join("vendor")).unwrap_or(0) as u16;
            let sriov_totalvfs = fs::read_to_string(p.join("sriov_totalvfs"))
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0);
            let sriov_numvfs = fs::read_to_string(p.join("sriov_numvfs"))
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0);
            let sriov_capable = sriov_totalvfs > 0 || sriov_numvfs > 0 || has_sriov_vfs(sys, &addr);
            let group = fs::read_link(p.join("iommu_group"))
                .ok()
                .and_then(|l| l.file_name()?.to_str()?.parse::<u32>().ok());
            let group_isolated = group
                .map(|g| group_is_isolated(&groups.join(g.to_string()).join("devices"), &addr))
                .unwrap_or(false);
            // Intel iGPU lives at 00:02.0 by convention.
            let is_integrated_intel = vendor_id == 0x8086 && addr.ends_with(":00:02.0");
            let is_integrated_amd = vendor_id == 0x1002 && shares_slot_with_amd_cpu(sys, &addr);
            gpus.push(Gpu {
                pci_addr: addr,
                vendor_id,
                is_integrated_intel,
                is_integrated_amd,
                sriov_totalvfs,
                sriov_capable,
                iommu_group: group,
                group_isolated,
            });
        }
    }
    Hardware {
        cpu_virt,
        iommu_enabled,
        cores,
        ram_mb,
        gpus,
    }
}

fn read_hex(p: &Path) -> Option<u32> {
    u32::from_str_radix(
        fs::read_to_string(p).ok()?.trim().trim_start_matches("0x"),
        16,
    )
    .ok()
}

/// AMD iGPUs have no fixed address. What sets them apart is that the CPU's own functions (security
/// processor, USB, audio; vendor 0x1022) sit on the same PCI slot, while every function of a
/// discrete Radeon carries the GPU vendor id 0x1002.
fn shares_slot_with_amd_cpu(sys: &Path, gpu_addr: &str) -> bool {
    let Some((slot, _)) = gpu_addr.rsplit_once('.') else {
        return false;
    };
    (0..8)
        .any(|f| read_hex(&sys.join(format!("bus/pci/devices/{slot}.{f}/vendor"))) == Some(0x1022))
}

/// True when a PCI function declares this GPU as its physical function (an enumerated SR-IOV VF).
fn has_sriov_vfs(sys: &Path, gpu_addr: &str) -> bool {
    let Ok(dir) = fs::read_dir(sys.join("bus/pci/devices")) else {
        return false;
    };
    dir.flatten().any(|e| {
        fs::read_link(e.path().join("physfn"))
            .ok()
            .and_then(|l| l.file_name().map(|n| n.to_string_lossy().into_owned()))
            .is_some_and(|n| n == gpu_addr)
    })
}

/// Isolated = every other device in the group is the GPU's own audio function
/// (class 0x0403 on the same slot) or a PCI bridge (class 0x0604).
fn group_is_isolated(devices: &Path, gpu_addr: &str) -> bool {
    let slot = gpu_addr.rsplit_once('.').map(|x| x.0).unwrap_or(gpu_addr);
    let Ok(rd) = fs::read_dir(devices) else {
        return false;
    };
    for d in rd.flatten() {
        let name = d.file_name().to_string_lossy().into_owned();
        if name == gpu_addr {
            continue;
        }
        // devices in the group are symlinks into /sys/devices; class is readable via the link
        let class = read_hex(&d.path().join("class")).unwrap_or(0) >> 8;
        if name.starts_with(&format!("{slot}.")) && class == 0x0403 {
            continue; // the GPU's own audio function
        }
        if class != 0x0604 {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gpu(intel: bool, sriov: u32, isolated: bool) -> Gpu {
        Gpu {
            pci_addr: if intel {
                "0000:00:02.0".into()
            } else {
                "0000:01:00.0".into()
            },
            vendor_id: if intel { 0x8086 } else { 0x10de },
            is_integrated_intel: intel,
            is_integrated_amd: false,
            sriov_totalvfs: sriov,
            sriov_capable: sriov > 0,
            iommu_group: Some(1),
            group_isolated: isolated,
        }
    }
    fn hw(virt: bool, iommu: bool, gpus: Vec<Gpu>) -> Hardware {
        Hardware {
            cpu_virt: virt,
            iommu_enabled: iommu,
            cores: 16,
            ram_mb: 32000,
            gpus,
        }
    }

    #[test]
    fn no_virt_is_unsupported() {
        assert_eq!(
            decide_tier(&hw(false, true, vec![])).tier,
            Tier::Unsupported
        );
    }
    #[test]
    fn bare_machine_is_t0() {
        assert_eq!(
            decide_tier(&hw(true, false, vec![gpu(true, 0, false)])).tier,
            Tier::T0
        );
    }
    #[test]
    fn intel_sriov_is_t1() {
        assert_eq!(
            decide_tier(&hw(true, true, vec![gpu(true, 7, false)])).tier,
            Tier::T1
        );
    }
    #[test]
    fn sriov_capable_igpu_is_t1_even_when_totalvfs_reads_zero() {
        let mut g = gpu(true, 0, false);
        g.sriov_capable = true; // driver reports VFs via sriov_numvfs / physfn instead
        assert_eq!(decide_tier(&hw(true, true, vec![g])).tier, Tier::T1);
    }

    #[test]
    fn igpu_plus_isolated_dgpu_is_t2() {
        assert_eq!(
            decide_tier(&hw(
                true,
                true,
                vec![gpu(true, 0, false), gpu(false, 0, true)]
            ))
            .tier,
            Tier::T2
        );
    }
    #[test]
    fn dgpu_only_is_t3() {
        assert_eq!(
            decide_tier(&hw(true, true, vec![gpu(false, 0, true)])).tier,
            Tier::T3
        );
    }
    #[test]
    fn unisolated_dgpu_stays_t0() {
        assert_eq!(
            decide_tier(&hw(
                true,
                true,
                vec![gpu(true, 0, false), gpu(false, 0, false)]
            ))
            .tier,
            Tier::T0
        );
    }
    #[test]
    fn iommu_off_blocks_gpu_tiers() {
        assert_eq!(
            decide_tier(&hw(
                true,
                false,
                vec![gpu(true, 7, false), gpu(false, 0, true)]
            ))
            .tier,
            Tier::T0
        );
    }

    /// Throwaway sysfs tree with IOMMU on; removed on drop.
    struct FakeSys(std::path::PathBuf);
    impl FakeSys {
        fn new(name: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("arbiter-probe-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("bus/pci/devices")).unwrap();
            fs::write(root.join("cpuinfo"), "processor : 0\nflags : fpu vmx\n").unwrap();
            fs::write(root.join("meminfo"), "MemTotal: 32768000 kB\n").unwrap();
            Self(root)
        }
        fn dev(&self, addr: &str, vendor: &str, class: &str, group: u32) -> std::path::PathBuf {
            use std::os::unix::fs::symlink;
            let dev = self.0.join("bus/pci/devices").join(addr);
            let grp = self.0.join(format!("kernel/iommu_groups/{group}"));
            fs::create_dir_all(&dev).unwrap();
            fs::create_dir_all(grp.join("devices")).unwrap();
            fs::write(dev.join("vendor"), vendor).unwrap();
            fs::write(dev.join("class"), class).unwrap();
            symlink(&grp, dev.join("iommu_group")).unwrap();
            symlink(&dev, grp.join("devices").join(addr)).unwrap();
            dev
        }
        fn collect(&self) -> Hardware {
            collect(&self.0, &self.0.join("cpuinfo"), &self.0.join("meminfo"))
        }
    }
    impl Drop for FakeSys {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn sriov_virtual_functions_are_not_extra_gpus() {
        let sys = FakeSys::new("vf");
        let pf = sys.dev("0000:00:02.0", "0x8086", "0x030000", 1);
        let vf = sys.dev("0000:00:02.1", "0x8086", "0x030000", 2);
        std::os::unix::fs::symlink(&pf, vf.join("physfn")).unwrap();
        let hw = sys.collect();
        assert_eq!(hw.gpus.len(), 1);
        assert!(hw.gpus[0].sriov_capable);
        assert_eq!(decide_tier(&hw).tier, Tier::T1);
    }

    /// An APU: iGPU isolated in its own group, CPU functions on the same slot.
    fn amd_apu(sys: &FakeSys) {
        sys.dev("0000:05:00.0", "0x1002", "0x030000", 1);
        sys.dev("0000:05:00.1", "0x1002", "0x040300", 1);
        sys.dev("0000:05:00.2", "0x1022", "0x108000", 2);
    }

    #[test]
    fn amd_igpu_does_not_count_as_an_isolated_dgpu() {
        let sys = FakeSys::new("apu-shared");
        amd_apu(&sys);
        sys.dev("0000:01:00.0", "0x10de", "0x030000", 3);
        sys.dev("0000:02:00.0", "0x144d", "0x010802", 3); // NVMe in the dGPU's group
        assert_eq!(decide_tier(&sys.collect()).tier, Tier::T0);
    }
    #[test]
    fn amd_igpu_plus_isolated_dgpu_is_t2() {
        let sys = FakeSys::new("apu-isolated");
        amd_apu(&sys);
        sys.dev("0000:01:00.0", "0x10de", "0x030000", 3);
        assert_eq!(decide_tier(&sys.collect()).tier, Tier::T2);
    }
    #[test]
    fn amd_igpu_alone_is_t0() {
        let sys = FakeSys::new("apu-only");
        amd_apu(&sys);
        assert_eq!(decide_tier(&sys.collect()).tier, Tier::T0);
    }
    #[test]
    fn single_discrete_radeon_is_still_t3() {
        let sys = FakeSys::new("radeon");
        sys.dev("0000:03:00.0", "0x1002", "0x030000", 1);
        sys.dev("0000:03:00.1", "0x1002", "0x040300", 1);
        assert_eq!(decide_tier(&sys.collect()).tier, Tier::T3);
    }
}
