# 0003 — CPU and RAM levers
**Status:** accepted (to be re-validated in Phase 0)
- Windows vCPU count can't change live → move vCPUs between cores (pin) and cap time (cgroup weight/max).
- RAM: virtio-balloon without GPU passthrough; virtio-mem with passthrough (VFIO disables balloon). virtio-mem on Windows is young: validate early. hv-balloon is an experiment only.
- Shared folder defaults to SMB/RDP drive redirection; virtiofs only after a combined memory-resize test.
- Windows is expected to count the balloon's pages as used memory. The daemon subtracts the measured balloon size (`Levers::guest_balloon_mb`) before applying the in-use + 1.5 GB floor; otherwise every shrink raises the floor and RAM oscillates. Not yet confirmed on a real VM (PHASE0 step 3).
