#![allow(clippy::io_other_error)]
use {ananicy_core::worker::PlatformError, std::time::Duration};

pub mod abi;
pub mod cgroup;
pub mod cgroups;
pub mod memstats;
pub mod mounts;
pub mod netlink;
pub mod priority;
pub mod process_info;
pub mod procfs;
pub mod service;
pub mod topology;
pub mod x3d;

use {
    abi::affinity,
    ananicy_core::{
        cgroup::CgroupIdentity,
        cpuset::CpuSet,
        worker::{PlatformActions, Tids},
    },
    cgroup::process::{CgroupProcessResolver, LinuxCgroupResolver, has_bandwidth_limit},
    mounts::{CgroupVersion, get_cgroup_info},
};

pub struct LinuxPlatform {
    cgroup_resolver: cgroup::process::CachingCgroupResolver<LinuxCgroupResolver>,
}

/// The hasher for the caches keyed by pid.
///
/// `foldhash` rather than `std`'s `RandomState`, and unlike the maps in
/// `ananicy-core` there is no security argument either way here: the key is a
/// 4-byte integer, so there is no string for an adversary to collide and
/// nothing to defend — a process that could aim the hash of its own pid could
/// already do anything at all. The only consideration is speed, and this is the
/// faster one.
///
/// See `docs/internals/MEMORY.md` § Hashing for the same trade on the name-keyed maps.
pub type PidHasher = foldhash::quality::RandomState;

impl LinuxPlatform {
    pub fn new() -> Self {
        let version = get_cgroup_info().version;
        let inner = LinuxCgroupResolver::new(version);
        Self {
            cgroup_resolver: cgroup::process::CachingCgroupResolver::new(
                inner,
                5000,
                Duration::from_secs(1),
            ),
        }
    }
}

impl Default for LinuxPlatform {
    fn default() -> Self {
        Self::new()
    }
}

impl PlatformActions for LinuxPlatform {
    fn is_realtime(&self, pid: i32) -> bool {
        // A task counts as realtime when it holds a static priority above zero,
        // which is what the policy and the priority together mean. Asking for
        // the policy instead (`sched_getscheduler`) would call a priority-zero
        // FIFO or RR task realtime, and miss a task that reports a priority
        // under any other policy; the reference asks for the priority, so the
        // two agree on the same machine.
        let size = std::mem::size_of::<crate::abi::sched_attr::sched_attr>() as u32;
        let mut attr = crate::abi::sched_attr::sched_attr {
            size,
            ..Default::default()
        };

        match crate::abi::sched_attr::sched_getattr(pid, &mut attr, size, 0) {
            // `sched_getattr` can report a partial struct on a kernel that grew
            // it, so a successful call may still leave the priority at zero —
            // which is the answer, not a failure to read it.
            Ok(()) => attr.sched_priority > 0,
            Err(_) => false,
        }
    }

    fn is_in_bandwidth_limited_cgroup(&self, pid: i32) -> bool {
        // Only the unified hierarchy has `cpu.max`, and the mount point is
        // where the resolver's cgroup path is rooted. Both reads are diagnostic:
        // a process that exited, a path we cannot resolve, or a cgroup with no
        // `cpu.max` file means "no limit found", not a failure.
        if !self.is_cgroup_v2() {
            return false;
        }
        let Some(identity) = self.process_cgroup(pid) else {
            return false;
        };
        let info = get_cgroup_info();
        if info.version != CgroupVersion::V2 || info.mount_point.as_os_str().is_empty() {
            return false;
        }
        has_bandwidth_limit(&identity, &info.mount_point)
    }

    fn get_start_time(&self, pid: i32) -> Option<u64> {
        crate::procfs::get_start_time(pid)
    }

    fn get_process_name(&self, pid: i32) -> String {
        crate::procfs::get_command_from_pid(pid)
    }

    fn is_cgroup_v2(&self) -> bool {
        mounts::cgroup_version() == CgroupVersion::V2
    }

    fn get_max_cores(&self) -> u32 {
        abi::affinity::get_max_number_of_cpus()
    }

    fn get_tids(&self, pid: i32) -> Result<Tids, PlatformError> {
        crate::procfs::get_tids(pid)
    }

    fn set_priority(&self, pid: i32, tids: &[i32], nice: i32) -> Result<(), PlatformError> {
        priority::set_priority(pid, tids, nice)
    }

    fn set_latency_nice(&self, pid: i32, tids: &[i32], lat_nice: i32) -> Result<(), PlatformError> {
        priority::set_latency_nice(pid, tids, lat_nice)
    }

    fn set_sched(
        &self,
        pid: i32,
        tids: &[i32],
        sched: &str,
        rtprio: u32,
    ) -> Result<(), PlatformError> {
        priority::set_sched(pid, tids, sched, rtprio)
    }

    fn set_io_priority(
        &self,
        pid: i32,
        tids: &[i32],
        ioclass: &str,
        ionice: i32,
    ) -> Result<(), PlatformError> {
        priority::set_io_priority(pid, tids, ioclass, ionice)
    }

    fn set_oom_score_adj(&self, pid: i32, oom_score_adj: i32) -> Result<(), PlatformError> {
        priority::set_oom_score_adjust(pid, oom_score_adj)
    }

    fn add_pid_to_cgroup(&self, pid: i32, cgroup: &str) -> Result<(), PlatformError> {
        let current = self.process_cgroup(pid);
        cgroups::add_pid_to_cgroup_with_current(pid, cgroup, current.as_ref())
    }

    fn set_cpu_weight(
        &self,
        pid: i32,
        weight: u32,
        policy: ananicy_core::config::ForeignCpuWeightPolicy,
    ) -> Result<(), PlatformError> {
        let identity = self.process_cgroup(pid).ok_or(PlatformError::NotFound)?;
        let path_str = identity
            .path
            .as_path()
            .to_str()
            .ok_or(PlatformError::NotFound)?;
        cgroups::set_cpu_weight_for_cgroup_with_policy(path_str, weight, policy)
    }

    fn set_affinity(&self, pid: i32, tids: &[i32], cpuset: &CpuSet) -> Result<(), PlatformError> {
        // The errno is already classified by `abi::affinity`, which knows the
        // difference between "the process is gone", "we may not do that" and
        // "nothing in the cpuset is available here". Collapsing all three into
        // `Unsupported` — as this used to — meant a process that exited while
        // its rule was being applied was logged as a rule failure rather than
        // as the expected disappearance, and a cpuset that did not fit the
        // process' allowed CPUs looked like an unsupported kernel.
        affinity::set_affinity(pid, tids, cpuset)
    }

    fn process_cgroup(&self, pid: i32) -> Option<CgroupIdentity> {
        self.cgroup_resolver.resolve(pid).unwrap_or(None)
    }
}

pub fn test_latnice_support() -> bool {
    priority::test_latnice_support()
}
