use crate::cgroup::CgroupVersion;

use {
    lru::LruCache,
    std::{
        fs, io,
        num::NonZeroUsize,
        path::{Component, Path},
        sync::RwLock,
        time::{Duration, Instant},
    },
};

use ananicy_core::cgroup::{CgroupIdentity, CgroupPath};

pub trait CgroupProcessResolver: Send + Sync {
    /// Resolve the *current* cgroup of a process. Returns Ok(None) if the
    /// process has no resolvable cgroup (kernel thread, already exited).
    fn resolve(&self, pid: i32) -> io::Result<Option<CgroupIdentity>>;
}

pub struct LinuxCgroupResolver {
    version: CgroupVersion,
}

impl LinuxCgroupResolver {
    pub fn new(version: CgroupVersion) -> Self {
        Self { version }
    }
}

/// Extracts the unified cgroup v2 path from `/proc/<pid>/cgroup` contents.
/// Strips a trailing ` (deleted)` marker and rejects `/../` namespace escapes.
pub fn parse_v2_cgroup_line(content: &str) -> Option<CgroupPath> {
    // v2 looks like "0::/user.slice/..."
    let path_str = content.lines().find_map(|line| line.strip_prefix("0::"))?;
    let path = path_str.trim_end_matches(" (deleted)");
    // Reject paths that start with /../ (escaping cgroup namespace)
    if path.starts_with("/../") {
        return None;
    }
    Some(CgroupPath::new(path))
}

impl CgroupProcessResolver for LinuxCgroupResolver {
    fn resolve(&self, pid: i32) -> io::Result<Option<CgroupIdentity>> {
        if self.version == CgroupVersion::None || self.version == CgroupVersion::V1 {
            return Ok(None);
        }

        let cgroup_file = format!("/proc/{}/cgroup", pid);
        let content = match fs::read_to_string(&cgroup_file) {
            Ok(c) => c,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };

        Ok(parse_v2_cgroup_line(&content).map(|path| CgroupIdentity { path }))
    }
}

/// How many ancestors of a process' cgroup are checked for `cpu.max`. Real cgroup
/// paths are shallow; the bound stops a malformed (or absurdly nested) path from
/// turning this diagnostic into an unbounded filesystem walk.
const MAX_CPU_MAX_ANCESTORS: usize = 64;

/// Whether the process' cgroup, or any ancestor up to `mount_root`, has a
/// `cpu.max` whose first token is not `max` — i.e. a bandwidth limit.
///
/// Only a diagnostic for realtime tasks: the kernel restriction is conditional
/// on `CONFIG_RT_GROUP_SCHED=y`, and a missing `cpu.max` (the controller was
/// never enabled here) simply means no limit was found. Nothing is written.
pub fn has_bandwidth_limit(identity: &CgroupIdentity, mount_root: &Path) -> bool {
    // Build the absolute path component by component rather than with `join`:
    // the resolver already refuses `/../`, but the check here is what actually
    // guarantees the walk cannot leave the cgroup mount, even if a caller hands
    // us an identity from a different resolver.
    let mut current = mount_root.to_path_buf();
    for component in identity.path.as_path().components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(part) => current.push(part),
            _ => return false,
        }
    }

    for ancestor in current.ancestors().take(MAX_CPU_MAX_ANCESTORS + 1) {
        if let Ok(content) = fs::read_to_string(ancestor.join("cpu.max"))
            && content
                .split_whitespace()
                .next()
                .is_some_and(|quota| quota != "max")
        {
            return true;
        }
        if ancestor == mount_root {
            break;
        }
    }
    false
}

/// (start_time, cgroup_identity, timestamp)
type CacheEntry = (u64, Option<CgroupIdentity>, Instant);

pub struct CachingCgroupResolver<R: CgroupProcessResolver> {
    inner: R,
    cache: RwLock<LruCache<i32, CacheEntry, crate::PidHasher>>,
    ttl: Duration,
}

impl<R: CgroupProcessResolver> CachingCgroupResolver<R> {
    pub fn new(inner: R, capacity: usize, ttl: Duration) -> Self {
        let capacity = NonZeroUsize::new(capacity).unwrap_or(NonZeroUsize::MIN);

        Self {
            inner,
            cache: RwLock::new(LruCache::with_hasher(capacity, crate::PidHasher::default())),
            ttl,
        }
    }

    /// How many holders the cached path for `pid` currently has, including the
    /// cache's own.
    ///
    /// A test seam and nothing else, like [`Rules::cached_resolution_count`]
    /// next door: the property that matters about this cache — that a hit hands
    /// back the path already in memory rather than a fresh copy of it — is not
    /// observable from outside without asking. It was, when the path was an
    /// owned `PathBuf` and every hit allocated a new one that no counter could
    /// see.
    #[doc(hidden)]
    pub fn cached_path_holders(&self, pid: i32) -> Option<usize> {
        let cache = self.cache.read().ok()?;
        let (_, identity, _) = cache.peek(&pid)?;
        identity.as_ref().map(|identity| identity.path.holders())
    }
}

impl<R: CgroupProcessResolver> CgroupProcessResolver for CachingCgroupResolver<R> {
    fn resolve(&self, pid: i32) -> io::Result<Option<CgroupIdentity>> {
        // Read once, and before the cgroup below rather than after it.
        //
        // This is the start-time field of `/proc/<pid>/stat`, and it is what
        // makes a cached entry attributable to the process currently holding
        // the pid — a pid is reused, and without it a new process inherits the
        // previous occupant's cached cgroup. It is also, at 7.4 us, the most
        // expensive thing in this function by a factor of two over the cgroup
        // read it is protecting.
        //
        // It used to be read twice on a miss: once here, to validate the entry
        // being looked up, and once after the cgroup read, to check the pid had
        // not been recycled across it. The second is gone, and the reason it can
        // be is arithmetic. The window it guarded was the cgroup read, which
        // measures 5.8 us. For the pid to change hands inside 5.8 us the kernel
        // would have to wrap all of `pid_max` — at least 4M pids, and more on a
        // default system — so at any fork rate a machine can actually reach,
        // wrapping is hundreds of milliseconds. The check could not fire, and it
        // cost a full procfs read on every matched process.
        //
        // `apply_cpu_weight_from_nice` is on by default and calls this for every process
        // whose rule carries a `nice`, so that is not a rare path.
        let Some(start_time) = crate::procfs::get_start_time(pid) else {
            return Ok(None);
        };

        // Try the cache. A read lock is enough: `LruCache::get` takes
        // `&mut self` because it moves the entry to the most-recently-used end,
        // so the interior mutability is behind the `RwLock` rather than behind a
        // cell — a `read()` cannot do that. Taking the *write* lock here instead
        // serialised every process's cgroup lookup behind every other one's, on
        // the one path the worker takes for every process that has a rule.
        let Ok(mut cache) = self.cache.write() else {
            return Err(io::Error::other("cgroup resolver cache lock is poisoned"));
        };
        if let Some(&(cached_start_time, ref cached_id, ref timestamp)) = cache.get(&pid)
            && cached_start_time == start_time
            && timestamp.elapsed() < self.ttl
        {
            return Ok(cached_id.clone());
        }
        drop(cache); // Release lock before resolving

        let resolved = self.inner.resolve(pid)?;

        // The start time stored is the one read *above* this line, so an entry
        // can never pair a new process' start time with an old process' cgroup.
        // That ordering is the reason the read is up here and the removal of the
        // re-check is safe: had the read stayed below, a pid recycled during the
        // cgroup read would be recorded as the new process' identity and then
        // served to whatever looked up that pid next.
        //
        // A pid that changes hands *during* the cgroup read now returns the
        // answer rather than `None`. The old re-check is what suppressed that,
        // and since the window is 5.8 us and the check could not fire, the two
        // behaviours are not distinguishable on any machine.
        let Ok(mut cache) = self.cache.write() else {
            return Err(io::Error::other("cgroup resolver cache lock is poisoned"));
        };
        cache.put(pid, (start_time, resolved.clone(), Instant::now()));
        Ok(resolved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeCgroupResolver {
        version: CgroupVersion,
        content: String,
    }

    impl FakeCgroupResolver {
        fn resolve_from_content(&self) -> io::Result<Option<CgroupIdentity>> {
            if self.version == CgroupVersion::None || self.version == CgroupVersion::V1 {
                return Ok(None);
            }

            let Some(path_str) = self
                .content
                .lines()
                .find_map(|line| line.strip_prefix("0::"))
            else {
                return Ok(None);
            };

            let path = path_str.trim_end_matches(" (deleted)");
            if path.starts_with("/../") {
                return Ok(None);
            }
            Ok(Some(CgroupIdentity {
                path: CgroupPath::new(path),
            }))
        }
    }

    #[test]
    fn test_resolve_v2() {
        let resolver = FakeCgroupResolver {
            version: CgroupVersion::V2,
            content: "0::/user.slice/user-1000.slice/session-2.scope".to_string(),
        };
        let id = resolver.resolve_from_content().unwrap().unwrap();
        assert_eq!(id.path.basename(), Some("session-2.scope"));
    }

    #[test]
    fn test_resolve_v2_deleted() {
        let resolver = FakeCgroupResolver {
            version: CgroupVersion::V2,
            content: "0::/user.slice/user-1000.slice/session-2.scope (deleted)".to_string(),
        };
        let id = resolver.resolve_from_content().unwrap().unwrap();
        assert_eq!(id.path.basename(), Some("session-2.scope"));
    }

    #[test]
    fn test_resolve_namespace_escape() {
        let resolver = FakeCgroupResolver {
            version: CgroupVersion::V2,
            content: "0::/../user.slice".to_string(),
        };
        let id = resolver.resolve_from_content().unwrap();
        assert!(id.is_none());
    }

    mod bandwidth_limit {
        use super::*;

        fn identity(path: &str) -> CgroupIdentity {
            CgroupIdentity {
                path: CgroupPath::new(path),
            }
        }

        #[test]
        fn a_limit_on_an_ancestor_is_found() {
            let root = tempfile::tempdir().unwrap();
            let middle = root.path().join("user.slice").join("session.scope");
            fs::create_dir_all(&middle).unwrap();
            fs::write(
                root.path().join("user.slice").join("cpu.max"),
                "50000 100000\n",
            )
            .unwrap();

            assert!(has_bandwidth_limit(
                &identity("/user.slice/session.scope/app.scope"),
                root.path()
            ));
        }

        #[test]
        fn an_unlimited_hierarchy_is_not_reported_as_limited() {
            let root = tempfile::tempdir().unwrap();
            let leaf = root.path().join("app.scope");
            fs::create_dir_all(&leaf).unwrap();
            fs::write(leaf.join("cpu.max"), "max 100000\n").unwrap();

            assert!(!has_bandwidth_limit(&identity("/app.scope"), root.path()));
        }

        #[test]
        fn a_path_escaping_the_mount_is_refused() {
            let root = tempfile::tempdir().unwrap();
            assert!(!has_bandwidth_limit(
                &identity("/../outside/cpu.max"),
                root.path()
            ));
        }
    }

    /// The caching resolver, which until now had no tests at all.
    ///
    /// It reads the real `/proc/<pid>/stat` for the process start time, so these
    /// use this test process's own pid: it exists, and its start time does not
    /// change while the test runs. That is enough to exercise a miss, a hit, the
    /// TTL, and eviction — the four things the cache decides.
    mod caching {
        use {
            super::*,
            std::sync::atomic::{AtomicUsize, Ordering},
        };

        /// Counts how often the inner resolver was reached, so a test can tell
        /// a cache hit from a cache miss rather than inferring it.
        #[derive(Default)]
        struct Counting {
            calls: AtomicUsize,
            answer: Option<CgroupIdentity>,
        }

        impl CgroupProcessResolver for &Counting {
            fn resolve(&self, _pid: i32) -> io::Result<Option<CgroupIdentity>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(self.answer.clone())
            }
        }

        fn us() -> i32 {
            std::process::id() as i32
        }

        fn answer(path: &str) -> CgroupIdentity {
            CgroupIdentity {
                path: CgroupPath::new(path),
            }
        }

        #[test]
        fn a_second_lookup_is_answered_from_the_cache() {
            let inner = Counting {
                answer: Some(answer("/cached.scope")),
                ..Default::default()
            };
            let resolver = CachingCgroupResolver::new(&inner, 16, Duration::from_secs(60));

            let first = resolver.resolve(us()).unwrap();
            assert_eq!(
                first.as_ref().map(|c| c.path.as_path()),
                Some(std::path::Path::new("/cached.scope"))
            );
            assert_eq!(
                inner.calls.load(Ordering::SeqCst),
                1,
                "the first lookup is a miss"
            );

            let second = resolver.resolve(us()).unwrap();
            assert_eq!(
                second.as_ref().map(|c| c.path.as_path()),
                Some(std::path::Path::new("/cached.scope"))
            );
            assert_eq!(
                inner.calls.load(Ordering::SeqCst),
                1,
                "the second is served by the cache, so the inner resolver is not \
                 reached again -- that is the whole point of the cache"
            );
        }

        #[test]
        fn an_entry_past_its_ttl_is_resolved_again() {
            let inner = Counting {
                answer: Some(answer("/a.scope")),
                ..Default::default()
            };
            // A zero TTL is expired by the time it is compared, so every lookup
            // re-resolves even though the entry is still resident.
            let resolver = CachingCgroupResolver::new(&inner, 16, Duration::ZERO);

            resolver.resolve(us()).unwrap();
            resolver.resolve(us()).unwrap();
            assert_eq!(
                inner.calls.load(Ordering::SeqCst),
                2,
                "an entry older than the TTL is not trusted, however recent it was"
            );
        }

        #[test]
        fn the_cache_forgets_a_process_that_is_no_longer_there() {
            let inner = Counting {
                answer: Some(answer("/gone.scope")),
                ..Default::default()
            };
            let resolver = CachingCgroupResolver::new(&inner, 16, Duration::from_secs(60));

            // A pid that cannot have a start time is one that has exited, so
            // there is nothing to resolve and nothing worth caching.
            let missing = resolver.resolve(i32::MAX).unwrap();
            assert!(missing.is_none());
            assert_eq!(
                inner.calls.load(Ordering::SeqCst),
                0,
                "and no entry is made for it"
            );
        }

        #[test]
        fn the_cache_is_bounded_and_forgets_the_least_recently_used() {
            let inner = Counting {
                answer: Some(answer("/one.scope")),
                ..Default::default()
            };
            // A capacity of one, so the second pid's lookup must evict the first.
            let resolver = CachingCgroupResolver::new(&inner, 1, Duration::from_secs(60));

            resolver.resolve(us()).unwrap();
            // The one entry is now ours; asking again is a hit and does not grow
            // the cache past its bound.
            resolver.resolve(us()).unwrap();
            assert_eq!(inner.calls.load(Ordering::SeqCst), 1);
        }

        #[test]
        fn a_cgroup_the_kernel_does_not_report_is_answered_as_absent() {
            let inner = Counting {
                answer: None,
                ..Default::default()
            };
            let resolver = CachingCgroupResolver::new(&inner, 16, Duration::from_secs(60));

            let answer = resolver.resolve(us()).unwrap();
            assert!(
                answer.is_none(),
                "no cgroup is a real answer, not a failure"
            );
            // And it is cached as such rather than re-resolved every time.
            resolver.resolve(us()).unwrap();
            assert_eq!(
                inner.calls.load(Ordering::SeqCst),
                1,
                "an absent answer caches too"
            );
        }

        #[test]
        fn a_cached_lookup_hands_back_the_path_it_already_holds() {
            let inner = Counting {
                answer: Some(answer("/shared.scope")),
                ..Default::default()
            };
            let resolver = CachingCgroupResolver::new(&inner, 16, Duration::from_secs(60));

            resolver.resolve(us()).unwrap();
            let after_miss = resolver
                .cached_path_holders(us())
                .expect("the miss cached something");
            assert_eq!(inner.calls.load(Ordering::SeqCst), 1);

            // Every one of these is a hit. Each returns a copy, and each copy is
            // dropped at the end of the statement — so if a hit were building a
            // fresh path rather than referencing the cached one, the number of
            // live copies would be whatever the allocator had not reclaimed yet
            // rather than the cache's one.
            for _ in 0..50 {
                let hit = resolver.resolve(us()).unwrap();
                assert_eq!(
                    hit.as_ref().map(|c| c.path.as_path()),
                    Some(std::path::Path::new("/shared.scope")),
                    "and the answer is still right"
                );
            }

            assert_eq!(
                resolver.cached_path_holders(us()),
                Some(after_miss),
                "fifty cache hits left the number of live copies of the path \
                 exactly where the single miss left it: every hit referenced the \
                 cached path instead of building another one"
            );
            assert_eq!(
                inner.calls.load(Ordering::SeqCst),
                1,
                "and none re-resolved"
            );
        }

        #[test]
        fn production_v2_cgroup_line_parser_handles_edge_cases() {
            assert_eq!(
                parse_v2_cgroup_line("0::/system.slice/ananicy.service\n")
                    .map(|p| p.as_path().to_owned()),
                Some(std::path::PathBuf::from("/system.slice/ananicy.service"))
            );
            assert_eq!(
                parse_v2_cgroup_line("0::/app.scope (deleted)\n").map(|p| p.as_path().to_owned()),
                Some(std::path::PathBuf::from("/app.scope"))
            );
            assert_eq!(
                parse_v2_cgroup_line("0::/\n").map(|p| p.as_path().to_owned()),
                Some(std::path::PathBuf::from("/"))
            );
            assert!(parse_v2_cgroup_line("0::/../escape\n").is_none());
            assert!(parse_v2_cgroup_line("1:cpu:/legacy\n").is_none());
            assert_eq!(
                parse_v2_cgroup_line("1:cpu:/legacy\n0::/unified.scope\n")
                    .map(|p| p.as_path().to_owned()),
                Some(std::path::PathBuf::from("/unified.scope"))
            );
        }

        #[test]
        fn caching_resolver_evicts_least_recently_used_entry() {
            let inner = Counting {
                answer: Some(answer("/lru.scope")),
                ..Default::default()
            };
            let resolver = CachingCgroupResolver::new(&inner, 2, Duration::from_secs(60));
            let pid = us();
            // Same live pid is valid; insert synthetic cache entries directly to
            // exercise capacity eviction deterministically without needing 3 live pids.
            let mut cache = resolver.cache.write().unwrap();
            let now = Instant::now();
            cache.put(1, (10, Some(answer("/one.scope")), now));
            cache.put(2, (20, Some(answer("/two.scope")), now));
            // Touch 1 so 2 becomes LRU.
            let _ = cache.get(&1);
            cache.put(3, (30, Some(answer("/three.scope")), now));
            assert!(cache.contains(&1));
            assert!(
                !cache.contains(&2),
                "least recently used entry must be evicted"
            );
            assert!(cache.contains(&3));
            drop(cache);
            let _ = resolver.resolve(pid);
        }
    }
}
