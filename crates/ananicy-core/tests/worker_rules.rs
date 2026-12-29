//! What the worker does with a matched rule.
//!
//! `worker_logging.rs` covers how the outcome is reported; this file covers the
//! mapping itself: which platform operations a rule's attributes trigger, and
//! which `apply_*` configuration flags suppress them. The platform is a
//! recorder, so the assertions are about the intended daemon behaviour and no
//! process is ever touched.

mod common;

use {
    ananicy_core::{config::ConfigSnapshot, worker::PlatformError},
    common::{
        Call, CapturedEvents, FakePlatform, capture_events, run_worker, run_worker_with, snapshot,
    },
    std::{collections::HashMap, sync::Arc},
};

/// The default configuration: every `apply_*` flag is on, so a rule attribute is
/// only suppressed when the test turns its flag off explicitly. Logging is off,
/// which `worker_logging.rs` covers.
fn all_attributes_enabled() -> ConfigSnapshot {
    ConfigSnapshot::default()
}

fn aliases(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(alias, cpuset)| (alias.to_string(), cpuset.to_string()))
        .collect()
}

#[test]
fn every_attribute_of_a_rule_is_applied() {
    let run = run_worker(
        all_attributes_enabled(),
        r#"{"name":"worker-test","nice":5,"latency_nice":-3,"sched":"idle",
            "ioclass":"best-effort","ionice":3,"oom_score_adj":100,"cgroup":"lowlatency",
            "cpuset":"0-3"}"#,
        FakePlatform::new().with_max_cores(8),
    );

    let calls = run.platform.calls();
    assert!(calls.contains(&Call::SetPriority { nice: 5 }));
    assert!(calls.contains(&Call::SetLatencyNice { value: -3 }));
    assert!(calls.contains(&Call::SetSched {
        sched: "idle".to_string(),
        rtprio: 1
    }));
    assert!(calls.contains(&Call::SetIoPriority {
        ioclass: "best-effort".to_string(),
        ionice: 3
    }));
    assert!(calls.contains(&Call::SetOomScoreAdj { value: 100 }));
    assert!(calls.contains(&Call::AddPidToCgroup {
        cgroup: "lowlatency".to_string()
    }));
    assert!(calls.contains(&Call::SetAffinity {
        cpuset: "0-3".to_string()
    }));
}

#[test]
fn a_missing_rtprio_defaults_to_one() {
    let run = run_worker(
        all_attributes_enabled(),
        r#"{"name":"worker-test","sched":"fifo"}"#,
        FakePlatform::new(),
    );

    assert!(run.platform.calls().contains(&Call::SetSched {
        sched: "fifo".to_string(),
        rtprio: 1
    }));
}

#[test]
fn a_missing_ionice_defaults_to_zero() {
    let run = run_worker(
        all_attributes_enabled(),
        r#"{"name":"worker-test","ioclass":"idle"}"#,
        FakePlatform::new(),
    );

    assert!(run.platform.calls().contains(&Call::SetIoPriority {
        ioclass: "idle".to_string(),
        ionice: 0
    }));
}

#[test]
fn latency_nice_falls_back_to_nice() {
    // A rule that only sets `nice` still moves the process's latency class,
    // which is the behaviour the `latency_nice` fallback exists for.
    let run = run_worker(
        all_attributes_enabled(),
        r#"{"name":"worker-test","nice":-4}"#,
        FakePlatform::new(),
    );

    assert!(
        run.platform
            .calls()
            .contains(&Call::SetLatencyNice { value: -4 })
    );
}

#[test]
fn an_explicit_latency_nice_wins_over_nice() {
    let run = run_worker(
        all_attributes_enabled(),
        r#"{"name":"worker-test","nice":-4,"latency_nice":5}"#,
        FakePlatform::new(),
    );

    assert!(
        run.platform
            .calls()
            .contains(&Call::SetLatencyNice { value: 5 })
    );
    assert!(
        !run.platform
            .calls()
            .contains(&Call::SetLatencyNice { value: -4 })
    );
}

#[test]
fn each_apply_flag_suppresses_only_its_own_attribute() {
    let cases: [(ConfigSnapshot, &str, &str); 7] = [
        (
            ConfigSnapshot {
                apply_nice: false,
                ..all_attributes_enabled()
            },
            "set_priority",
            "set_latency_nice",
        ),
        (
            ConfigSnapshot {
                apply_latnice: false,
                ..all_attributes_enabled()
            },
            "set_latency_nice",
            "set_priority",
        ),
        (
            ConfigSnapshot {
                apply_sched: false,
                ..all_attributes_enabled()
            },
            "set_sched",
            "set_priority",
        ),
        (
            ConfigSnapshot {
                apply_ionice: false,
                ..all_attributes_enabled()
            },
            "set_io_priority",
            "set_priority",
        ),
        (
            ConfigSnapshot {
                apply_oom_score_adj: false,
                ..all_attributes_enabled()
            },
            "set_oom_score_adj",
            "set_priority",
        ),
        (
            ConfigSnapshot {
                apply_cgroups: false,
                ..all_attributes_enabled()
            },
            "add_pid_to_cgroup",
            "set_priority",
        ),
        (
            ConfigSnapshot {
                apply_cpuset: false,
                ..all_attributes_enabled()
            },
            "set_affinity",
            "set_priority",
        ),
    ];

    let rule = r#"{"name":"worker-test","nice":1,"sched":"idle","ioclass":"idle",
        "oom_score_adj":5,"cgroup":"low","cpuset":"0-1"}"#;

    for (config, suppressed, still_applied) in cases {
        let run = run_worker(config, rule, FakePlatform::new().with_max_cores(8));
        let calls = run.platform.calls();

        assert!(
            run.platform.calls_of(suppressed).is_empty(),
            "{suppressed} must not be called when it is disabled, got {calls:?}"
        );
        assert!(
            !run.platform.calls_of(still_applied).is_empty(),
            "{still_applied} must still be applied, got {calls:?}"
        );
    }
}

#[test]
fn a_cpuset_alias_is_resolved_before_the_affinity_call() {
    let run = run_worker_with(
        all_attributes_enabled(),
        r#"{"name":"worker-test","cpuset":"big-cores"}"#,
        FakePlatform::new().with_max_cores(8),
        aliases(&[("big-cores", "4-7")]),
        ananicy_core::types::Pid(42),
        "worker-test",
    );

    assert!(run.platform.calls().contains(&Call::SetAffinity {
        cpuset: "4-7".to_string()
    }));
}

#[test]
fn an_unparseable_cpuset_is_reported_as_a_failure() {
    let run = run_worker(
        all_attributes_enabled(),
        r#"{"name":"worker-test","cpuset":"not-a-cpuset"}"#,
        FakePlatform::new().with_max_cores(8),
    );

    assert!(
        !run.platform
            .calls()
            .iter()
            .any(|call| matches!(call, Call::SetAffinity { .. }))
    );
    // The rule's only attribute was refused and nothing was applied, so this is
    // a failure rather than a partial one — a cpuset that cannot be parsed is
    // the whole of what the rule asked for.
    assert!(
        run.events
            .contains(tracing::Level::ERROR, "Failed to apply")
    );
}

#[test]
fn a_cpuset_naming_a_cpu_outside_the_machine_is_rejected() {
    // The mask is built with `get_max_cores` CPUs, so a rule mentioning CPU 63
    // on an 8-CPU machine cannot be honoured.
    let run = run_worker(
        all_attributes_enabled(),
        r#"{"name":"worker-test","cpuset":"60-63"}"#,
        FakePlatform::new().with_max_cores(8),
    );

    assert!(
        !run.platform
            .calls()
            .iter()
            .any(|call| matches!(call, Call::SetAffinity { .. }))
    );
}

#[test]
fn nice_is_mirrored_into_a_cgroup_v2_cpu_weight() {
    // On cgroup v2 the kernel ignores `nice` for bandwidth control, so the
    // daemon mirrors it into `cpu.weight` on top of setting the nice value.
    let run = run_worker(
        all_attributes_enabled(),
        r#"{"name":"worker-test","nice":0}"#,
        FakePlatform::cgroup_v2(),
    );

    assert!(
        run.platform
            .calls()
            .contains(&Call::SetCpuWeight { weight: 100 })
    );
}

#[test]
fn the_cpu_weight_mirror_is_skipped_for_an_already_realtime_process() {
    // `cpu.weight` only applies to fair-class tasks. On a realtime process the
    // write cannot help it and can reweight unrelated CFS siblings in whatever
    // cgroup it already lives in, so only the nice value is applied.
    let run = run_worker(
        all_attributes_enabled(),
        r#"{"name":"worker-test","nice":0}"#,
        FakePlatform::realtime_on_cgroup_v2(),
    );

    assert!(
        run.platform
            .calls()
            .contains(&Call::SetPriority { nice: 0 })
    );
    assert!(
        !run.platform
            .calls()
            .iter()
            .any(|call| matches!(call, Call::SetCpuWeight { .. })),
        "no cgroup may be reweighted for a realtime process: {:?}",
        run.platform.calls()
    );
}

#[test]
fn a_rule_moving_an_rt_process_to_cfs_mirrors_its_nice_into_cpu_weight() {
    // The mirror has to decide on the task's class *after* the rule: an RT task
    // put back into the fair class by `sched: normal` is exactly the case where
    // `cpu.weight` matters again. Deciding on the pre-rule sample silently
    // dropped the write for this process.
    let run = run_worker(
        all_attributes_enabled(),
        r#"{"name":"worker-test","nice":0,"sched":"normal"}"#,
        FakePlatform::realtime_on_cgroup_v2().becomes_cfs_after_set_sched(),
    );

    let calls = run.platform.calls();
    assert!(calls.contains(&Call::SetPriority { nice: 0 }));
    assert!(calls.contains(&Call::SetSched {
        sched: "normal".to_string(),
        rtprio: 1
    }));
    assert!(
        calls.contains(&Call::SetCpuWeight { weight: 100 }),
        "nice must now be mirrored into cpu.weight for the fair-class task: {calls:?}"
    );
}

#[test]
fn a_rule_making_a_cfs_process_realtime_does_not_mirror_its_nice() {
    // Mirror case in the other direction: `fifo` with the default rtprio makes
    // the task realtime in this very event. Writing `cpu.weight` afterwards
    // would reweight unrelated CFS siblings without helping the RT task.
    let run = run_worker(
        all_attributes_enabled(),
        r#"{"name":"worker-test","nice":0,"sched":"fifo"}"#,
        FakePlatform::cgroup_v2().becomes_realtime_after_set_sched(),
    );

    let calls = run.platform.calls();
    assert!(calls.contains(&Call::SetPriority { nice: 0 }));
    assert!(calls.contains(&Call::SetSched {
        sched: "fifo".to_string(),
        rtprio: 1
    }));
    assert!(
        !calls
            .iter()
            .any(|call| matches!(call, Call::SetCpuWeight { .. })),
        "no cgroup may be reweighted for the now-realtime task: {calls:?}"
    );
}

#[test]
fn a_cfs_process_with_nice_and_no_sched_still_mirrors_its_nice() {
    // No regression for the ordinary case, and a check that moving the mirror
    // past `set_sched` kept it ahead of the remaining attributes.
    let run = run_worker(
        all_attributes_enabled(),
        r#"{"name":"worker-test","nice":0,"latency_nice":-3,"ioclass":"idle",
            "oom_score_adj":5,"cgroup":"low","cpuset":"0-1"}"#,
        FakePlatform::cgroup_v2().with_max_cores(8),
    );

    assert_eq!(
        run.platform.calls(),
        vec![
            Call::SetPriority { nice: 0 },
            Call::SetLatencyNice { value: -3 },
            Call::SetCpuWeight { weight: 100 },
            Call::SetIoPriority {
                ioclass: "idle".to_string(),
                ionice: 0
            },
            Call::SetOomScoreAdj { value: 5 },
            Call::AddPidToCgroup {
                cgroup: "low".to_string()
            },
            Call::SetAffinity {
                cpuset: "0-1".to_string()
            },
        ],
        "nice, latnice, then the mirror, then the remaining attributes"
    );
}

#[test]
fn a_failing_cpu_weight_does_not_prevent_the_nice_value() {
    let run = run_worker(
        snapshot(true),
        r#"{"name":"worker-test","nice":0}"#,
        FakePlatform::cgroup_v2().failing("set_cpu_weight", PlatformError::Unsupported),
    );

    assert!(
        run.platform
            .calls()
            .contains(&Call::SetPriority { nice: 0 })
    );
    assert!(run.events.contains(tracing::Level::INFO, "worker-test(42)"));
}

#[test]
fn the_cpu_weight_mirror_can_be_switched_off() {
    // The mirror writes into the cgroup the process already belongs to, so it
    // reweights that cgroup's other tasks too. `apply_cpu_weight_from_nice` is the
    // operator's way to keep the nice value and drop the side effect.
    let run = run_worker(
        ConfigSnapshot {
            apply_cpu_weight_from_nice: false,
            ..all_attributes_enabled()
        },
        r#"{"name":"worker-test","nice":0}"#,
        FakePlatform::cgroup_v2(),
    );

    assert!(
        run.platform
            .calls()
            .contains(&Call::SetPriority { nice: 0 }),
        "the nice value itself is still applied"
    );
    assert!(
        !run.platform
            .calls()
            .iter()
            .any(|call| matches!(call, Call::SetCpuWeight { .. })),
        "but no cgroup is reweighted"
    );
}

#[test]
fn no_cpu_weight_is_mirrored_on_a_cgroup_v1_host() {
    let run = run_worker(
        all_attributes_enabled(),
        r#"{"name":"worker-test","nice":0}"#,
        FakePlatform::new(),
    );

    assert!(
        !run.platform
            .calls()
            .iter()
            .any(|call| matches!(call, Call::SetCpuWeight { .. }))
    );
}

#[test]
fn a_realtime_process_is_not_moved_into_a_rule_cgroup() {
    // The cgroup v2 kernel limitation: a realtime task's cgroup must not be
    // changed. The rule's cgroup is therefore skipped, which is the workaround
    // working rather than a failure — the reference logs at debug and still
    // reports the rule as applied, and this daemon no longer warns on every
    // realtime process on every cgroup-v2 host. The workaround only skips the
    // rule's cgroup and gates the bandwidth-limit warning; there is no root move.
    let run = run_worker(
        all_attributes_enabled(),
        r#"{"name":"worker-test","nice":1,"cgroup":"lowlatency"}"#,
        FakePlatform::realtime_on_cgroup_v2(),
    );

    assert!(
        !run.platform
            .calls()
            .iter()
            .any(|call| matches!(call, Call::AddPidToCgroup { cgroup } if cgroup == "lowlatency")),
        "the rule's cgroup must not be applied to a realtime process"
    );
    assert!(
        !run.platform
            .calls()
            .iter()
            .any(|call| matches!(call, Call::AddPidToCgroup { .. })),
        "and the process must not be moved to a cgroup of the option's choosing either"
    );
    assert!(
        !run.events
            .contains(tracing::Level::WARN, "partially failed")
    );
}

#[test]
fn a_rule_that_makes_a_process_realtime_skips_its_own_cgroup_in_the_same_event() {
    // D2: `set_sched` runs before the cgroup decision. The pre-rule sample says
    // CFS, so without a re-check the task would become realtime and then be
    // moved into the rule's bandwidth-limited cgroup in this very event.
    let run = run_worker(
        all_attributes_enabled(),
        r#"{"name":"worker-test","sched":"fifo","cgroup":"lowlatency"}"#,
        FakePlatform::cgroup_v2().becomes_realtime_after_set_sched(),
    );

    assert!(run.platform.calls().contains(&Call::SetSched {
        sched: "fifo".to_string(),
        rtprio: 1
    }));
    assert!(
        !run.platform
            .calls()
            .iter()
            .any(|call| matches!(call, Call::AddPidToCgroup { .. })),
        "the rule's cgroup must be skipped once the policy made the task realtime: {:?}",
        run.platform.calls()
    );
}

#[test]
fn a_rule_that_keeps_a_process_cfs_still_applies_its_cgroup() {
    // The re-check must not turn into a blanket skip for every rule carrying a
    // `sched`: a failed policy change leaves the task CFS, and the cgroup is
    // still applied.
    let run = run_worker(
        all_attributes_enabled(),
        r#"{"name":"worker-test","sched":"fifo","cgroup":"lowlatency"}"#,
        FakePlatform::cgroup_v2(),
    );

    assert!(run.platform.calls().contains(&Call::AddPidToCgroup {
        cgroup: "lowlatency".to_string()
    }));
}

#[test]
fn a_realtime_process_on_cgroup_v1_still_gets_its_cgroup() {
    // The limitation is specific to the unified hierarchy.
    let run = run_worker(
        all_attributes_enabled(),
        r#"{"name":"worker-test","nice":1,"cgroup":"lowlatency"}"#,
        FakePlatform::realtime_on_cgroup_v1(),
    );

    assert!(run.platform.calls().contains(&Call::AddPidToCgroup {
        cgroup: "lowlatency".to_string()
    }));
}

#[test]
fn a_realtime_process_on_cgroup_v2_is_not_moved_at_all() {
    // The reference moves a realtime process to the hierarchy root, where no
    // bandwidth limit applies. That is not something this daemon can do: the
    // ownership check classifies the root as foreign in every configuration, so
    // the write is refused before it reaches the kernel. Asserting that *no*
    // cgroup write is attempted is what protects the process -- the earlier
    // hazard this test covered was a relative target resolving into our own
    // delegated subtree and hijacking the process into our service cgroup, and
    // "no move at all" rules that out as well as the root write did.
    let run = run_worker(
        snapshot(false),
        r#"{"name":"worker-test","nice":1}"#,
        FakePlatform::realtime_on_cgroup_v2(),
    );

    assert!(
        !run.platform
            .calls()
            .iter()
            .any(|call| matches!(call, Call::AddPidToCgroup { .. })),
        "a realtime process on cgroup v2 must not be moved between cgroups"
    );
}

#[test]
fn a_non_realtime_process_is_left_in_its_cgroup() {
    let run = run_worker(
        snapshot(false),
        r#"{"name":"worker-test","nice":1}"#,
        FakePlatform::cgroup_v2(),
    );

    assert!(
        !run.platform
            .calls()
            .iter()
            .any(|call| matches!(call, Call::AddPidToCgroup { .. }))
    );
}

/// With the option off, the cgroup a rule names *is* applied to a realtime
/// process — that is what "switched off" means. This is the only place the
/// flag's value is observed through a platform call: the other read of it is in
/// the scan loop, which only logs.
///
/// The rule has to name a cgroup. `apply_rule` reaches `add_pid_to_cgroup` only
/// through `rule.cgroup()`, so a cgroup-less rule takes the same path with the
/// flag on or off and cannot tell the two apart.
#[test]
fn the_realtime_workaround_can_be_switched_off() {
    let mut config = snapshot(false);
    config.cgroup_realtime_workaround = false;

    let run = run_worker(
        config,
        r#"{"name":"worker-test","nice":1,"cgroup":"lowlatency"}"#,
        FakePlatform::realtime_on_cgroup_v2(),
    );

    assert!(
        run.platform.calls().contains(&Call::AddPidToCgroup {
            cgroup: "lowlatency".to_string()
        }),
        "with the workaround off the rule's cgroup is applied like any other: {:?}",
        run.platform.calls()
    );
}

#[test]
fn a_process_without_a_rule_is_never_touched() {
    let config = all_attributes_enabled();
    let run = run_worker(
        config,
        r#"{"name":"somebody-else","nice":1}"#,
        FakePlatform::new(),
    );

    assert!(
        run.platform.calls().is_empty(),
        "a process without a matching rule must not be modified: {:?}",
        run.platform.calls()
    );
}

#[test]
fn an_attribute_of_the_wrong_type_is_ignored() {
    let run = run_worker(
        all_attributes_enabled(),
        r#"{"name":"worker-test","nice":"5","sched":7,"cpuset":["0"]}"#,
        FakePlatform::new().with_max_cores(8),
    );

    assert!(
        run.platform.calls().is_empty(),
        "an attribute of the wrong type must be skipped, got {:?}",
        run.platform.calls()
    );
}

#[test]
fn the_swapper_process_is_ignored() {
    // PID 0 is the idle thread; applying rules to it would be meaningless and
    // would flood the log.
    let run = run_worker_with(
        all_attributes_enabled(),
        r#"{"name":"worker-test","nice":1}"#,
        FakePlatform::new(),
        HashMap::new(),
        ananicy_core::types::Pid(0),
        "worker-test",
    );

    assert!(run.platform.calls().is_empty());
}

#[test]
fn a_name_regex_rule_is_matched_by_the_worker() {
    let run = run_worker_with(
        all_attributes_enabled(),
        r#"{"name":"java","name_regex":"^java[0-9.]*$","nice":3}"#,
        FakePlatform::new(),
        HashMap::new(),
        ananicy_core::types::Pid(10),
        "java17",
    );

    assert!(
        run.platform
            .calls()
            .contains(&Call::SetPriority { nice: 3 })
    );
}

#[test]
fn a_nix_wrapped_executable_is_unwrapped_before_matching() {
    // NixOS wraps executables as `.foo-wrapped`, and the rule is written for
    // `foo`.
    let run = run_worker_with(
        all_attributes_enabled(),
        r#"{"name":"foo","nice":7}"#,
        FakePlatform::new(),
        HashMap::new(),
        ananicy_core::types::Pid(7),
        ".foo-wrapped",
    );

    assert!(
        run.platform
            .calls()
            .contains(&Call::SetPriority { nice: 7 })
    );
}

#[test]
fn a_truncated_nix_wrapped_executable_is_unwrapped_before_matching() {
    // procfs truncates `comm` to 15 characters, so `.abcdefghij-wrapped`
    // arrives as `.abcdefghij-wra` — cut off inside the `-wrapped` suffix.
    let run = run_worker_with(
        all_attributes_enabled(),
        r#"{"name":"abcdefghij","nice":9}"#,
        FakePlatform::new(),
        HashMap::new(),
        ananicy_core::types::Pid(8),
        ".abcdefghij-wra",
    );

    assert!(
        run.platform
            .calls()
            .contains(&Call::SetPriority { nice: 9 })
    );
}

#[test]
fn a_dotted_name_that_is_not_a_wrapper_is_matched_as_is() {
    let run = run_worker_with(
        all_attributes_enabled(),
        r#"{"name":".hidden","nice":4}"#,
        FakePlatform::new(),
        HashMap::new(),
        ananicy_core::types::Pid(9),
        ".hidden",
    );

    assert!(
        run.platform
            .calls()
            .contains(&Call::SetPriority { nice: 4 })
    );
}

#[test]
fn an_unknown_ioclass_does_not_hide_the_rest_of_the_rule() {
    // A typo in one attribute must not silently cost the process the others: a
    // rule whose `ioclass` the platform drops as unrecognised still gets its
    // oom_score_adj, cgroup and cpuset applied, because the attribute is
    // reported as a skipped one rather than as a failure of the whole rule.
    let run = run_worker(
        all_attributes_enabled(),
        r#"{"name":"worker-test","ioclass":"bogus","ionice":3,
            "oom_score_adj":-500,"cgroup":"lowlatency","cpuset":"0-1"}"#,
        FakePlatform::new().with_max_cores(8).failing(
            "set_io_priority",
            PlatformError::Skipped("unknown class".into()),
        ),
    );

    let calls = run.platform.calls();
    assert!(calls.contains(&Call::SetOomScoreAdj { value: -500 }));
    assert!(calls.contains(&Call::AddPidToCgroup {
        cgroup: "lowlatency".to_string()
    }));
    assert!(calls.contains(&Call::SetAffinity {
        cpuset: "0-1".to_string()
    }));
}

/// `apply_ioclass` is accepted and reported, and it does nothing.
///
/// It is a key of the original Ananicy configuration, where it silenced the
/// message the daemon printed when it set an I/O class. The C++ rewrite has one
/// `ioprio_set` call covering both the class and the priority, so it had nothing
/// for the key to gate and left it inert — the state this daemon is in too.
/// Turning it into a real gate here would change what an existing configuration
/// does, which is the one thing a rewrite must not do.
#[test]
fn apply_ioclass_does_not_gate_anything() {
    let rule = r#"{"name":"worker-test","ioclass":"idle","ionice":3}"#;

    for apply_ioclass in [true, false] {
        let run = run_worker(
            ConfigSnapshot {
                apply_ioclass,
                ..all_attributes_enabled()
            },
            rule,
            FakePlatform::new(),
        );

        assert!(
            run.platform.calls().contains(&Call::SetIoPriority {
                ioclass: "idle".to_string(),
                ionice: 3,
            }),
            "the class is applied whether apply_ioclass is {apply_ioclass}: {:?}",
            run.platform.calls()
        );
    }
}

/// One attribute failing must not cost the rule the rest of them.
///
/// The reference applies whatever it can and carries on: `test_errno` returns
/// -1 on failure, and every caller tests `if (!set_X(…))`, which is false for
/// -1, so a rejected `sched_setscheduler` is treated as success. This daemon
/// returned `Err`, which aborted the rule — so a rule naming an `ionice` that
/// was perfectly valid lost it because `sched` asked for a policy the kernel
/// would not take. `sched_setscheduler(SCHED_FIFO, 0)` and `(…, 200)` both
/// return EINVAL, so this was reachable with a plausible rule file.
///
/// Not every failure is the same kind of event, and the log line is honest
/// either way: the outcome is `Partial`, carrying the first error, rather than
/// `Applied` or a wholesale failure.
#[test]
fn a_failing_attribute_does_not_abandon_the_rest_of_the_rule() {
    let rule = r#"{
        "name": "worker-test",
        "sched": "fifo",
        "rtprio": 1,
        "ioclass": "idle",
        "ionice": 3,
        "oom_score_adj": 100,
        "cpuset": "0-1"
    }"#;

    let run = run_worker(
        all_attributes_enabled(),
        rule,
        FakePlatform::new().failing(
            "set_sched",
            PlatformError::Io(std::io::Error::from_raw_os_error(22)),
        ),
    );

    let calls = run.platform.calls();
    assert!(
        calls.contains(&Call::SetSched {
            sched: "fifo".to_string(),
            rtprio: 1
        }),
        "the failing attribute was still attempted: {calls:?}"
    );
    for expected in [
        Call::SetIoPriority {
            ioclass: "idle".to_string(),
            ionice: 3,
        },
        Call::SetOomScoreAdj { value: 100 },
        Call::SetAffinity {
            cpuset: "0-1".to_string(),
        },
    ] {
        assert!(
            calls.contains(&expected),
            "{expected:?} was never applied, because an earlier attribute failed: {calls:?}"
        );
    }
}

/// A `cpuset` alias that resolves to nothing is the documented way of saying
/// "do not touch this process' affinity" — `little-cores` on a host with no
/// little cores. It is a decision, so it is not reported as a failure.
#[test]
fn an_empty_cpuset_alias_is_a_skip_and_not_a_partial_failure() {
    let run = run_worker_with(
        all_attributes_enabled(),
        r#"{"name":"worker-test","nice":1,"cpuset":"little-cores"}"#,
        FakePlatform::new(),
        aliases(&[("little-cores", "")]),
        ananicy_core::types::Pid(42),
        "worker-test",
    );

    assert!(
        !run.platform
            .calls()
            .iter()
            .any(|call| matches!(call, Call::SetAffinity { .. })),
        "an empty alias must not widen or narrow affinity"
    );
    assert!(
        run.platform
            .calls()
            .contains(&Call::SetPriority { nice: 1 }),
        "the rest of the rule still applied: {:?}",
        run.platform.calls()
    );
    assert!(
        !run.events
            .contains(tracing::Level::WARN, "partially failed")
    );
}

/// A `nice` value at the edge of `i64` must not overflow the `cpu.weight`
/// mirror's exponent.
///
/// The mirror used `powi(-nice as i32)`. For `"nice": -2147483648` the negation
/// overflows: a debug or instrumented build panics the worker thread — and under
/// `panic = "abort"`, the daemon — while a release build wraps to `i32::MIN` and
/// gets an infinity from `powi`, which saturates to `u32::MAX` and clamps to
/// `cpu.weight = 10000`. Neither is worth having, and only a hostile or
/// mistyped rule file reaches it.
/// Out-of-range numeric rule attributes are rejected per-attribute at rule load
/// without dropping valid sibling attributes in the same rule.
#[test]
fn out_of_range_numeric_attributes_are_rejected_without_dropping_siblings() {
    for nice in [
        "-2147483648",
        "-21",
        "20",
        "2147483647",
        "-9223372036854775808",
        "9223372036854775808",
    ] {
        let run = run_worker(
            all_attributes_enabled(),
            &format!(r#"{{"name":"worker-test","nice":{nice},"oom_score_adj":100}}"#),
            FakePlatform::cgroup_v2(),
        );
        let calls = run.platform.calls();
        assert!(
            !calls
                .iter()
                .any(|c| matches!(c, Call::SetPriority { .. } | Call::SetCpuWeight { .. })),
            "out-of-range nice={nice} must be rejected: {calls:?}"
        );
        assert!(
            calls.contains(&Call::SetOomScoreAdj { value: 100 }),
            "valid sibling attribute must still apply when nice={nice} is rejected: {calls:?}"
        );
    }

    // Check rtprio (1..=99), ionice (0..=7), latency_nice (-20..=19), oom_score_adj (-1000..=1000)
    let run = run_worker(
        all_attributes_enabled(),
        r#"{"name":"worker-test","rtprio":0,"sched":"fifo","ionice":8,"ioclass":"best-effort","latency_nice":20,"oom_score_adj":1001,"nice":5}"#,
        FakePlatform::new(),
    );
    let calls = run.platform.calls();
    assert!(calls.contains(&Call::SetPriority { nice: 5 }));
    assert!(
        !calls
            .iter()
            .any(|c| matches!(c, Call::SetLatencyNice { .. }))
    );
    assert!(
        !calls
            .iter()
            .any(|c| matches!(c, Call::SetOomScoreAdj { .. }))
    );
    assert!(calls.contains(&Call::SetIoPriority {
        ioclass: "best-effort".to_string(),
        ionice: 0,
    }));
}

#[test]
fn oversized_cgroup_rule_names_are_rejected_at_load() {
    use ananicy_core::{config::Config, rules::Rules};
    let config = Arc::new(Config::new(ConfigSnapshot::default()));
    let mut rules = Rules::new(config);
    let too_long_component = "a".repeat(256);
    assert!(!rules.load_rule_from_string(&format!(r#"{{"cgroup":"{too_long_component}"}}"#)));
    let valid_nested = format!("{}/{}", "a".repeat(200), "b".repeat(200));
    assert!(rules.load_rule_from_string(&format!(r#"{{"cgroup":"{valid_nested}"}}"#)));
    assert!(rules.load_rule_from_string(&format!(
        r#"{{"name":"app","nice":3,"cgroup":"{too_long_component}"}}"#
    )));
    let rule = rules.get_rule("app").expect("rule loads without cgroup");
    assert_eq!(rule.nice(), Some(3));
    assert_eq!(rule.cgroup(), None);
}

/// Feeds several processes to one worker, so state the worker keeps between
/// events (such as the parsed-cpuset cache) is exercised.
fn run_worker_for_processes(
    rules: &[&str],
    processes: &[(i32, &str)],
    cpuset_aliases: HashMap<String, String>,
) -> Arc<FakePlatform> {
    use {
        ananicy_core::{
            config::Config,
            process::Process,
            rules::{Rules, SharedRules},
            types::Pid,
            worker::Worker,
        },
        std::sync::{atomic::AtomicBool, mpsc},
    };

    let config = Arc::new(Config::new(all_attributes_enabled()));
    let mut rule_set = Rules::new(config.clone());
    for rule in rules {
        assert!(rule_set.load_rule_from_string(rule), "invalid rule: {rule}");
    }

    let (tx, rx) = mpsc::channel();
    for (pid, name) in processes {
        tx.send(Process::new(Pid(*pid), (*name).to_string()).with_authoritative_name())
            .unwrap();
    }
    drop(tx);

    let platform = Arc::new(FakePlatform::new().with_max_cores(16));
    Worker::new(
        config,
        SharedRules::new(rule_set),
        platform.clone(),
        cpuset_aliases,
        rx,
        None,
        Arc::new(AtomicBool::new(false)),
    )
    .work_loop();
    platform
}

#[test]
fn a_cpuset_is_parsed_once_for_several_matching_processes() {
    let platform = run_worker_for_processes(
        &[r#"{"name":"alpha","cpuset":"4-7"}"#],
        &[(41, "alpha"), (42, "alpha")],
        HashMap::new(),
    );

    let affinity_calls = platform.calls_of("set_affinity");
    assert_eq!(affinity_calls.len(), 2);
    assert!(
        affinity_calls.iter().all(|call| *call
            == Call::SetAffinity {
                cpuset: "4-7".to_string()
            }),
        "both processes must get the same cpuset: {affinity_calls:?}"
    );
    assert_eq!(
        platform.max_cores_calls(),
        1,
        "the second process must reuse the cached parse; get_max_cores is only \
         called on a miss"
    );
}

#[test]
fn different_cpusets_get_different_cached_entries() {
    let platform = run_worker_for_processes(
        &[
            r#"{"name":"alpha","cpuset":"0-3"}"#,
            r#"{"name":"beta","cpuset":"8-11"}"#,
        ],
        &[(41, "alpha"), (42, "beta")],
        HashMap::new(),
    );

    let affinity_calls = platform.calls_of("set_affinity");
    assert_eq!(affinity_calls.len(), 2);
    assert!(affinity_calls.contains(&Call::SetAffinity {
        cpuset: "0-3".to_string()
    }));
    assert!(affinity_calls.contains(&Call::SetAffinity {
        cpuset: "8-11".to_string()
    }));
    assert_eq!(
        platform.max_cores_calls(),
        2,
        "two distinct cpusets must be parsed separately; a key-ignoring lookup \
         would apply one process' affinity to the other"
    );
}

#[test]
fn an_alias_and_its_literal_cpuset_share_the_same_cache_entry() {
    let platform = run_worker_for_processes(
        &[
            r#"{"name":"aliased","cpuset":"big-cores"}"#,
            r#"{"name":"literal","cpuset":"4-7"}"#,
        ],
        &[(41, "aliased"), (42, "literal")],
        aliases(&[("big-cores", "4-7")]),
    );

    let affinity_calls = platform.calls_of("set_affinity");
    assert_eq!(affinity_calls.len(), 2);
    assert!(
        affinity_calls.iter().all(|call| *call
            == Call::SetAffinity {
                cpuset: "4-7".to_string()
            }),
        "the keyed value must be the resolved string, not the alias: {affinity_calls:?}"
    );
    assert_eq!(
        platform.max_cores_calls(),
        1,
        "both rules resolve to the same cpuset and should parse it only once"
    );
}

/// Feeds one worker several events and returns the captured log, so the
/// once-per-pid realtime warning can be counted across a burst.
fn run_worker_events(
    snapshot: ConfigSnapshot,
    rule: &str,
    platform: Arc<FakePlatform>,
    pids: &[i32],
) -> CapturedEvents {
    use {
        ananicy_core::{
            config::Config,
            process::Process,
            rules::{Rules, SharedRules},
            types::Pid,
            worker::Worker,
        },
        std::sync::{atomic::AtomicBool, mpsc},
        tracing::Level,
        tracing_subscriber::filter::LevelFilter,
    };

    let filter = LevelFilter::from_level(Level::from(&snapshot.loglevel));
    let config = Arc::new(Config::new(snapshot));
    let mut rules = Rules::new(config.clone());
    assert!(rules.load_rule_from_string(rule), "invalid rule: {rule}");
    let (tx, rx) = mpsc::channel();
    for pid in pids {
        tx.send(Process::new(Pid(*pid), "worker-test".to_string()).with_authoritative_name())
            .unwrap();
    }
    drop(tx);

    let worker_platform = platform.clone();
    capture_events(filter, || {
        Worker::new(
            config,
            SharedRules::new(rules),
            worker_platform,
            HashMap::new(),
            rx,
            None,
            Arc::new(AtomicBool::new(false)),
        )
        .work_loop();
    })
}

#[test]
fn the_bandwidth_limited_warning_fires_once_per_pid_per_burst() {
    let platform = Arc::new(FakePlatform::realtime_on_cgroup_v2().in_bandwidth_limited_cgroup());
    let events = run_worker_events(
        snapshot(false),
        r#"{"name":"worker-test","nice":1}"#,
        platform,
        &[42, 42, 42, 43],
    );

    let warnings: Vec<_> = events
        .all()
        .into_iter()
        .filter(|(level, message)| {
            *level == tracing::Level::WARN && message.contains("bandwidth-limited cgroup")
        })
        .collect();
    assert_eq!(
        warnings.len(),
        2,
        "one warning for pid 42's three events and one for pid 43: {:?}",
        events.all()
    );
}

#[test]
fn no_bandwidth_warning_is_emitted_without_a_limit() {
    let events = run_worker_events(
        snapshot(false),
        r#"{"name":"worker-test","nice":1}"#,
        Arc::new(FakePlatform::realtime_on_cgroup_v2()),
        &[42, 42],
    );
    assert!(
        !events.contains(tracing::Level::WARN, "bandwidth-limited cgroup"),
        "an unlimited cgroup is not the Q2 condition: {:?}",
        events.all()
    );
}

/// Benchmark mode sets the shutdown flag without delivering a signal, so the
/// sender stays alive. A worker blocked on `recv()` never noticed and the
/// monitor's `join` hung forever; the flag must stop it on its own.
#[test]
fn the_shutdown_flag_stops_the_worker_with_an_open_channel() {
    use {
        ananicy_core::{
            config::{Config, ConfigSnapshot},
            process::Process,
            rules::{Rules, SharedRules},
            worker::Worker,
        },
        std::{
            sync::{
                atomic::{AtomicBool, Ordering},
                mpsc,
            },
            thread,
            time::Duration,
        },
    };

    let config = Arc::new(Config::new(ConfigSnapshot::default()));
    let rules = SharedRules::new(Rules::new(config.clone()));
    let (tx, rx) = mpsc::channel::<Process>();
    let shutdown = Arc::new(AtomicBool::new(false));
    let worker = Worker::new(
        config,
        rules,
        Arc::new(FakePlatform::new()),
        HashMap::new(),
        rx,
        None,
        shutdown.clone(),
    );
    let handle = worker.start().expect("the worker thread must spawn");

    // Give the worker time to reach the receive loop, then stop it without
    // closing the channel: `tx` is deliberately kept alive until after join.
    thread::sleep(Duration::from_millis(50));
    shutdown.store(true, Ordering::SeqCst);
    let (count, _) = handle.join().expect("the worker returns on the flag");
    assert_eq!(count, 0, "no events were sent");
    drop(tx);
}

#[test]
fn pid_one_is_never_tuned() {
    use {
        ananicy_core::{
            config::{Config, ConfigSnapshot},
            process::Process,
            rules::{Rules, SharedRules},
            worker::Worker,
        },
        std::sync::{atomic::AtomicBool, mpsc},
    };

    let config = Arc::new(Config::new(ConfigSnapshot::default()));
    let mut rules = Rules::new(config.clone());
    assert!(rules.load_rule_from_string(r#"{"name":"init","nice":-20}"#));
    let (tx, rx) = mpsc::channel();
    tx.send(
        Process::new(ananicy_core::types::Pid(1), "init".to_string()).with_authoritative_name(),
    )
    .unwrap();
    drop(tx);

    let platform = Arc::new(FakePlatform::new());
    let (count, _) = Worker::new(
        config,
        SharedRules::new(rules),
        platform.clone(),
        HashMap::new(),
        rx,
        None,
        Arc::new(AtomicBool::new(false)),
    )
    .work_loop();
    assert_eq!(count, 1);
    assert!(
        platform.calls().is_empty(),
        "PID 1 is init and must be left alone"
    );
}

#[test]
fn a_matching_start_time_is_still_tuned() {
    use {
        ananicy_core::{
            config::{Config, ConfigSnapshot},
            process::Process,
            rules::{Rules, SharedRules},
            worker::Worker,
        },
        std::sync::{atomic::AtomicBool, mpsc},
    };

    let config = Arc::new(Config::new(ConfigSnapshot::default()));
    let mut rules = Rules::new(config.clone());
    assert!(rules.load_rule_from_string(r#"{"name":"live","nice":5}"#));
    let (tx, rx) = mpsc::channel();
    tx.send(
        Process::new(ananicy_core::types::Pid(42), "live".to_string())
            .with_authoritative_name()
            .with_start_time(Some(1)),
    )
    .unwrap();
    drop(tx);

    let platform = Arc::new(FakePlatform::new().with_start_time(1));
    Worker::new(
        config,
        SharedRules::new(rules),
        platform.clone(),
        HashMap::new(),
        rx,
        None,
        Arc::new(AtomicBool::new(false)),
    )
    .work_loop();
    assert!(
        platform.calls().contains(&Call::SetPriority { nice: 5 }),
        "a live process must not be skipped by the recycling guard"
    );
}

/// An exec event can be queued while the pid is recycled. The start time
/// captured at event time must be rechecked before any tuning happens.
#[test]
fn a_recycled_pid_is_not_tuned() {
    use {
        ananicy_core::{
            config::{Config, ConfigSnapshot},
            process::Process,
            rules::{Rules, SharedRules},
            worker::Worker,
        },
        std::sync::{atomic::AtomicBool, mpsc},
    };

    let config = Arc::new(Config::new(ConfigSnapshot::default()));
    let mut rules = Rules::new(config.clone());
    assert!(rules.load_rule_from_string(r#"{"name":"recycled","nice":-5}"#));
    let (tx, rx) = mpsc::channel();
    tx.send(
        Process::new(ananicy_core::types::Pid(42), "recycled".to_string())
            .with_authoritative_name()
            .with_start_time(Some(1)),
    )
    .unwrap();
    drop(tx);

    let platform = Arc::new(FakePlatform::new().with_start_time(2));
    let (count, _) = Worker::new(
        config,
        SharedRules::new(rules),
        platform.clone(),
        HashMap::new(),
        rx,
        None,
        Arc::new(AtomicBool::new(false)),
    )
    .work_loop();
    assert_eq!(count, 1, "the event was received, then rejected");
    assert!(
        platform.calls().is_empty(),
        "no tuning may reach the new pid"
    );
}
