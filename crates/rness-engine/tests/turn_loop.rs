//! M1 exit criteria: headless turns against a scripted fake provider,
//! fully committed to the log and replayable — including tool round
//! trips, mid-turn steering, retryable failures, and cancellation.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rness_engine::inbox::Pending;
use rness_engine::session::branch::SessionStore;
use rness_engine::session::replay::replay;
use rness_engine::tools::{Tool, ToolRegistry};
use rness_engine::turn::provider::{Provider, ProviderError, StepOutcome, StepRequest};
use rness_engine::turn::{run_turn, TurnConfig, TurnError};
use rness_protocol::events::*;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn middle_region_preserves_neighbors_and_rejects_invalid_endpoints() {
    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::new(dir.path());
    let mut log = store.create(None).unwrap();
    for text in ["before".into(), "middle ".repeat(3000), "after".into()] {
        log.append(&SessionEvent::UserMessage(UserMessage {
            intent: UserIntent::Followup,
            content: vec![ContentPart::Text { text }],
            source: None,
        }))
        .unwrap();
    }
    let provider = Scripted::new(vec![StepOutcome::Committed(assistant(
        "summary",
        StopReason::EndTurn,
        vec![],
    ))]);
    assert!(rness_engine::turn::compaction::reduce_region(
        &store,
        &mut log,
        &provider,
        "",
        &[],
        &compact_policy(100000),
        false,
        Some(1..2),
        &CancellationToken::new()
    )
    .await
    .unwrap());
    let context = replay(&store, log.session()).unwrap().context;
    assert_eq!(context.turns.len(), 3);
    let rendered = serde_json::to_value(&context.turns).unwrap();
    assert_eq!(rendered[0]["User"]["content"][0]["text"], "before");
    assert!(rendered[1]["User"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .ends_with("summary"));
    assert_eq!(rendered[2]["User"]["content"][0]["text"], "after");
    assert!(!rendered.to_string().contains("middle middle"));
    let invalid = rness_engine::turn::compaction::reduce_region(
        &store,
        &mut log,
        &provider,
        "",
        &[],
        &compact_policy(100000),
        false,
        Some(2..4),
        &CancellationToken::new(),
    )
    .await;
    assert!(invalid.is_err());
}

#[tokio::test]
async fn failed_empty_and_nonshrinking_summaries_preserve_region_after_reopen() {
    for (outcome, expected) in [
        (
            StepOutcome::Failed {
                error: ProviderError {
                    code: "TEST",
                    message: "failed".into(),
                    retryable: false,
                    retry_after: None,
                },
                partial: vec![],
            },
            "failed: TEST: failed",
        ),
        (
            StepOutcome::Committed(assistant("", StopReason::EndTurn, vec![])),
            "empty",
        ),
        (
            StepOutcome::Committed(assistant(&"long".repeat(5000), StopReason::EndTurn, vec![])),
            "non_shrinking",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let mut log = store.create(None).unwrap();
        log.append(&SessionEvent::UserMessage(UserMessage {
            intent: UserIntent::Followup,
            content: vec![ContentPart::Text {
                text: "original".repeat(1000),
            }],
            source: None,
        }))
        .unwrap();
        let session = log.session().clone();
        let original = replay(&store, &session).unwrap().context;
        let provider = Scripted::new(vec![outcome]);
        assert!(!rness_engine::turn::compaction::reduce_region(
            &store,
            &mut log,
            &provider,
            "",
            &[],
            &compact_policy(100000),
            false,
            Some(0..1),
            &CancellationToken::new()
        )
        .await
        .unwrap());
        drop(log);
        let mut log = store.open(&session).unwrap();
        let size = log.read_all().unwrap().len();
        rness_engine::turn::compaction::recover(&mut log).unwrap();
        assert_eq!(log.read_all().unwrap().len(), size);
        assert_eq!(replay(&store, &session).unwrap().context, original);
        assert!(log.read_all().unwrap().iter().any(|e| matches!(&e.event,
            SessionEvent::CompactionFinished { outcome, .. } if outcome == expected)));
    }
}

#[tokio::test]
async fn compaction_uses_configured_prompts() {
    struct CapturesPrompts;
    #[async_trait]
    impl Provider for CapturesPrompts {
        fn model(&self) -> &str {
            "test"
        }
        async fn step(&self, request: StepRequest<'_>, _: &CancellationToken) -> StepOutcome {
            assert_eq!(request.system, "Configured system prompt");
            assert!(
                matches!(&request.context.turns.last().unwrap(), rness_engine::session::projection::ModelTurn::User { content }
                if matches!(&content[0], ContentPart::Text { text } if text == "Configured user prompt"))
            );
            StepOutcome::Committed(assistant("brief", StopReason::EndTurn, vec![]))
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::new(dir.path());
    let mut log = store.create(None).unwrap();
    log.append(&SessionEvent::UserMessage(UserMessage {
        intent: UserIntent::Followup,
        content: vec![ContentPart::Text {
            text: "original ".repeat(1000),
        }],
        source: None,
    }))
    .unwrap();
    let mut policy = compact_policy(100000);
    policy.system_prompt = "Configured system prompt".into();
    policy.prompt = "Configured user prompt".into();
    assert!(rness_engine::turn::compaction::reduce_region(
        &store,
        &mut log,
        &CapturesPrompts,
        "",
        &[],
        &policy,
        false,
        Some(0..1),
        &CancellationToken::new()
    )
    .await
    .unwrap());
}

#[tokio::test]
async fn compaction_omits_unsupported_output_limit() {
    struct RejectsOutputLimit;
    #[async_trait]
    impl Provider for RejectsOutputLimit {
        fn model(&self) -> &str {
            "subscription"
        }
        fn supports_max_output_tokens(&self) -> bool {
            false
        }
        async fn step(&self, request: StepRequest<'_>, _: &CancellationToken) -> StepOutcome {
            assert_eq!(request.context.config.max_output_tokens, None);
            StepOutcome::Committed(assistant("brief", StopReason::EndTurn, vec![]))
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::new(dir.path());
    let mut log = store.create(None).unwrap();
    log.append(&SessionEvent::UserMessage(UserMessage {
        intent: UserIntent::Followup,
        content: vec![ContentPart::Text {
            text: "original ".repeat(1000),
        }],
        source: None,
    }))
    .unwrap();
    assert!(rness_engine::turn::compaction::reduce_region(
        &store,
        &mut log,
        &RejectsOutputLimit,
        "",
        &[],
        &compact_policy(100000),
        false,
        Some(0..1),
        &CancellationToken::new()
    )
    .await
    .unwrap());
}

#[test]
fn interrupted_compaction_recovery_is_idempotent_and_preserves_checkpoint() {
    for committed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let mut log = store.create(None).unwrap();
        let start = log
            .append(&SessionEvent::CompactionStarted {
                model: "test".into(),
                sources: vec![],
                estimated_input: 10,
                request: serde_json::json!({"system":"summary", "turns":[]}),
            })
            .unwrap();
        if committed {
            log.append(&SessionEvent::Compaction(Compaction {
                replaces: vec![],
                summary: "retained".into(),
                model: "test".into(),
            }))
            .unwrap();
        }
        let session = log.session().clone();
        drop(log);
        let mut log = store.open(&session).unwrap();
        rness_engine::turn::compaction::recover(&mut log).unwrap();
        let recovered_len = log.read_all().unwrap().len();
        drop(log);
        let mut log = store.open(&session).unwrap();
        rness_engine::turn::compaction::recover(&mut log).unwrap();
        assert_eq!(log.read_all().unwrap().len(), recovered_len);
        let history = log.read_all().unwrap();
        let finishes: Vec<_> = history
            .iter()
            .filter_map(|e| match &e.event {
                SessionEvent::CompactionFinished {
                    started, outcome, ..
                } => Some((started, outcome.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            finishes,
            vec![(
                &start.id,
                if committed {
                    "committed_before_interruption"
                } else {
                    "interrupted"
                }
            )]
        );
        assert_eq!(
            history
                .iter()
                .filter(|e| matches!(e.event, SessionEvent::Compaction(_)))
                .count(),
            usize::from(committed)
        );
    }
}

#[test]
fn route_meter_changes_estimate_without_changing_context() {
    let context = rness_engine::session::projection::ModelContext {
        turns: vec![rness_engine::session::projection::ModelTurn::User {
            content: vec![ContentPart::Text {
                text: "test".repeat(200),
            }],
        }],
        ..Default::default()
    };
    let original = context.clone();
    let default = rness_engine::turn::compaction::Meter::default();
    let dense = rness_engine::turn::compaction::Meter {
        bytes_per_token: 2,
        ..default.clone()
    };
    assert!(dense.measure(&context, "system", &[]) > default.measure(&context, "system", &[]));
    assert_eq!(context, original);
    let mut invalid = compact_policy(1000);
    invalid.meter.bytes_per_token = 0;
    assert!(invalid.validate().is_err());
    invalid.meter.bytes_per_token = 4;
    invalid.meter.output_reserve = 1000;
    assert!(invalid.validate().is_err());
}

fn compact_policy(threshold: u64) -> rness_engine::turn::compaction::Policy {
    rness_engine::turn::compaction::Policy {
        meter: Default::default(),
        summary_profile: None,
        threshold_tokens: threshold,
        retain_tokens: 40,
        summary_tokens: 100,
        system_prompt: "Summarize without tools.".into(),
        prompt: "Create a continuation briefing.".into(),
        max_overflow_retries: 1,
        max_compactions: 2,
        prune_threshold: 8192,
        prune_head: 4096,
        prune_tail: 1024,
    }
}

#[tokio::test]
async fn pre_step_compaction_and_overflow_retry_rederive_from_log() {
    for (overflow, policy_key) in [
        (false, "test/fake-1"),
        (true, "test/fake-1"),
        (false, "default"),
        (true, "default"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let mut log = store.create(None).unwrap();
        log.append(&SessionEvent::RequestConfig(CallConfig {
            selection: Some(ModelSelection {
                route: "test".into(),
                model: "fake-1".into(),
            }),
            ..Default::default()
        }))
        .unwrap();
        for text in ["old ".repeat(3000), "recent".into()] {
            log.append(&SessionEvent::UserMessage(UserMessage {
                intent: UserIntent::Followup,
                content: vec![ContentPart::Text { text }],
                source: None,
            }))
            .unwrap();
        }
        let mut steps = vec![];
        if overflow {
            steps.push(StepOutcome::Failed {
                error: ProviderError {
                    code: "CONTEXT_OVERFLOW",
                    retryable: false,
                    retry_after: None,
                    message: "too long".into(),
                },
                partial: vec![],
            });
        }
        steps.push(StepOutcome::Committed(assistant(
            "brief",
            StopReason::EndTurn,
            vec![],
        )));
        steps.push(StepOutcome::Committed(assistant(
            "done",
            StopReason::EndTurn,
            vec![],
        )));
        let provider = Scripted::new(steps);
        let config = TurnConfig {
            compaction: [(
                policy_key.into(),
                compact_policy(if overflow { 100000 } else { 1000 }),
            )]
            .into(),
            ..Default::default()
        };
        // Keep only the latest message in this fixture.
        let mut config = config;
        config.compaction.get_mut(policy_key).unwrap().retain_tokens = 1;
        let frames = Mutex::new(Vec::new());
        let outcome = run_turn(
            &store,
            &mut log,
            &provider,
            &ToolRegistry::default(),
            &config,
            &CancellationToken::new(),
            &mut Vec::new,
            1,
            &|frame| frames.lock().unwrap().push(frame),
            None,
        )
        .await
        .unwrap();
        assert_eq!(outcome, TurnOutcome::Completed);
        let frames = frames.into_inner().unwrap();
        use rness_protocol::frames::Frame;
        let estimates: Vec<_> = frames
            .iter()
            .filter_map(|f| match f {
                Frame::ContextUsage {
                    session,
                    estimated_tokens,
                    threshold_tokens,
                } => {
                    assert_eq!(session, log.session());
                    assert_eq!(
                        *threshold_tokens,
                        Some(config.compaction[policy_key].threshold_tokens)
                    );
                    Some(*estimated_tokens)
                }
                _ => None,
            })
            .collect();
        assert!(estimates.first().unwrap() > estimates.last().unwrap());
        for (index, frame) in frames.iter().enumerate() {
            if matches!(frame, Frame::StepStarted { .. }) {
                assert!(matches!(frames[index - 1], Frame::ContextUsage { .. }));
            }
        }
        if !overflow {
            let start = frames
                .iter()
                .position(|f| matches!(f, Frame::CompactionStarted { .. }))
                .unwrap();
            assert!(
                matches!(frames[start - 1], Frame::ContextUsage { estimated_tokens, threshold_tokens: Some(threshold), .. } if estimated_tokens >= threshold)
            );
            assert!(estimates.last().unwrap() < &config.compaction[policy_key].threshold_tokens);
        }
        // Audit payloads stay on disk; the cached history elides them.
        let history = log.read_all().unwrap();
        assert_eq!(
            history
                .iter()
                .filter(|e| matches!(e.event, SessionEvent::Compaction(_)))
                .count(),
            1
        );
        let started = history
            .iter()
            .find(|e| matches!(e.event, SessionEvent::CompactionStarted { .. }))
            .unwrap();
        // The summarizer input is not stored (reconstructable from sources).
        assert!(
            matches!(&started.event, SessionEvent::CompactionStarted { request, sources, estimated_input, .. }
            if request.is_null() && !sources.is_empty() && *estimated_input > 0)
        );
        assert!(!history
            .iter()
            .any(|e| matches!(e.event, SessionEvent::CompactionRequest { .. })));
        let raw = std::fs::read_to_string(dir.path().join(log.session()).join("session.v1.jsonl"))
            .unwrap();
        assert!(!raw.contains("\"request\"") && !raw.contains("compaction/request"));
        // Committed: the summary is the result, so its stream is not kept
        // (rness.record_stream is off by default).
        assert!(history.iter().any(|e| matches!(&e.event, SessionEvent::CompactionFinished { started: id, outcome, usage, chunks }
            if id == &started.id && outcome == "committed" && usage.input_tokens == 1 && chunks.is_empty())));
        let context = replay(&store, log.session()).unwrap().context;
        assert!(!context.sources.contains(&started.id));
        let texts = provider.seen_texts.lock().unwrap();
        assert!(texts.last().unwrap().contains("brief"));
        assert!(texts.last().unwrap().contains("recent"));
        assert!(!texts.last().unwrap().contains("old old"));
        assert!(provider.steps.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn context_usage_matches_request_meter_not_reported_usage() {
    use rness_engine::turn::compaction::Meter;
    use rness_protocol::frames::Frame;
    for policy_key in [None, Some("default"), Some("test/fake-1")] {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let mut log = store.create(None).unwrap();
        log.append(&SessionEvent::RequestConfig(CallConfig {
            selection: Some(ModelSelection {
                route: "test".into(),
                model: "fake-1".into(),
            }),
            max_output_tokens: Some(200),
            ..Default::default()
        }))
        .unwrap();
        let mut previous = assistant("previous", StopReason::EndTurn, vec![]);
        previous.usage.input_tokens = 179300;
        log.append(&SessionEvent::AssistantMessage(previous))
            .unwrap();
        log.append(&SessionEvent::UserMessage(UserMessage {
            intent: UserIntent::Followup,
            content: vec![ContentPart::Text {
                text: "small context".into(),
            }],
            source: None,
        }))
        .unwrap();
        let mut config = TurnConfig {
            system: "system overhead".into(),
            ..Default::default()
        };
        let mut meter = Meter::default();
        if let Some(key) = policy_key {
            let mut policy = compact_policy(165000);
            policy.meter = Meter {
                bytes_per_token: 2,
                output_reserve: 300,
                ..Default::default()
            };
            meter = policy.meter.clone();
            config.compaction.insert(key.into(), policy);
            if key != "default" {
                config
                    .compaction
                    .insert("default".into(), compact_policy(100000));
            }
        }
        let context = replay(&store, log.session()).unwrap().context;
        let expected = meter.pressure(&context, &config.system, &[]);
        assert_eq!(
            expected,
            meter.measure(&context, &config.system, &[]) + meter.output_reserve.max(200)
        );
        let provider = Scripted::new(vec![StepOutcome::Committed(assistant(
            "done",
            StopReason::EndTurn,
            vec![],
        ))]);
        let observed = Mutex::new(Vec::new());
        run_turn(
            &store,
            &mut log,
            &provider,
            &ToolRegistry::default(),
            &config,
            &CancellationToken::new(),
            &mut Vec::new,
            1,
            &|f| observed.lock().unwrap().push(f),
            None,
        )
        .await
        .unwrap();
        let frames = observed.into_inner().unwrap();
        let usage = frames
            .iter()
            .filter_map(|f| match f {
                Frame::ContextUsage {
                    estimated_tokens,
                    threshold_tokens,
                    ..
                } => Some((*estimated_tokens, *threshold_tokens)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(!usage.is_empty());
        assert!(usage
            .iter()
            .all(|v| *v == (expected, policy_key.map(|_| 165000))));
        assert_ne!(expected, 179300);
        assert!(!frames
            .iter()
            .any(|f| matches!(f, Frame::CompactionStarted { .. })));
        // The new metadata remains ephemeral and has a stable wire shape.
        let frame = frames
            .iter()
            .find(|f| matches!(f, Frame::ContextUsage { .. }))
            .unwrap();
        let wire = serde_json::to_value(frame).unwrap();
        assert_eq!(wire["type"], "context_usage");
        assert_eq!(serde_json::from_value::<Frame>(wire).unwrap(), *frame);
    }
}

#[tokio::test]
async fn calibration_scales_pressure_and_commit_records_estimate() {
    use rness_engine::turn::compaction::{calibration, Meter};
    use rness_protocol::frames::Frame;
    // (seed estimate, seed real input, expects compaction)
    // ratio 2.0: the meter under-counts; calibrated pressure crosses the
    // threshold even though the raw estimate stays below it.
    // ratio None (legacy message without estimate): raw pressure, no compaction.
    for (seeded, expect_compaction) in [(true, true), (false, false)] {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let mut log = store.create(None).unwrap();
        log.append(&SessionEvent::RequestConfig(CallConfig {
            selection: Some(ModelSelection {
                route: "test".into(),
                model: "fake-1".into(),
            }),
            ..Default::default()
        }))
        .unwrap();
        let mut previous = assistant(&"old ".repeat(3000), StopReason::EndTurn, vec![]);
        previous.usage.input_tokens = 150;
        previous.usage.cache_read_tokens = 50;
        previous.estimated_input = if seeded { 100 } else { 0 }; // real/est = 2.0
        log.append(&SessionEvent::AssistantMessage(previous))
            .unwrap();
        log.append(&SessionEvent::UserMessage(UserMessage {
            intent: UserIntent::Followup,
            content: vec![ContentPart::Text {
                text: "recent ".repeat(50),
            }],
            source: None,
        }))
        .unwrap();
        let replayed = replay(&store, log.session()).unwrap();
        let ratio = calibration(&replayed.history);
        assert_eq!(ratio, seeded.then_some(2.0));
        let raw = Meter::default().pressure(&replayed.context, "", &[]);
        let threshold = raw + raw / 2; // raw < threshold < 2*raw
        let config = TurnConfig {
            compaction: [("test/fake-1".into(), compact_policy(threshold))].into(),
            ..Default::default()
        };
        let mut steps = vec![];
        if expect_compaction {
            steps.push(StepOutcome::Committed(assistant(
                "brief",
                StopReason::EndTurn,
                vec![],
            )));
        }
        steps.push(StepOutcome::Committed(assistant(
            "done",
            StopReason::EndTurn,
            vec![],
        )));
        let provider = Scripted::new(steps);
        let frames = Mutex::new(Vec::new());
        run_turn(
            &store,
            &mut log,
            &provider,
            &ToolRegistry::default(),
            &config,
            &CancellationToken::new(),
            &mut Vec::new,
            1,
            &|f| frames.lock().unwrap().push(f),
            None,
        )
        .await
        .unwrap();
        let frames = frames.into_inner().unwrap();
        let compacted = frames
            .iter()
            .any(|f| matches!(f, Frame::CompactionStarted { .. }));
        assert_eq!(compacted, expect_compaction, "seeded={seeded}");
        if seeded {
            // Published estimates are calibrated: the first Measuring frame
            // reports roughly twice the raw estimate.
            let first = frames
                .iter()
                .find_map(|f| match f {
                    Frame::ContextUsage {
                        estimated_tokens, ..
                    } => Some(*estimated_tokens),
                    _ => None,
                })
                .unwrap();
            assert!(first > raw, "calibrated {first} should exceed raw {raw}");
        }
        // The committed step recorded its own estimate for future calibration.
        let history = store.history(log.session()).unwrap();
        let last = history
            .iter()
            .rev()
            .find_map(|e| match &e.event {
                SessionEvent::AssistantMessage(m) => Some(m),
                _ => None,
            })
            .unwrap();
        assert!(last.estimated_input > 0);
        // Post-compaction the ratio derives from the newest step's own
        // estimate — bounded, not the stale pre-compaction provider count.
        let ratio = calibration(&history).unwrap();
        assert!((0.25..=4.0).contains(&ratio));
    }
}

#[tokio::test]
async fn calibration_clamps_degenerate_ratios_and_skips_missing_data() {
    use rness_engine::turn::compaction::calibration;
    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::new(dir.path());
    let mut log = store.create(None).unwrap();
    assert_eq!(calibration(&store.history(log.session()).unwrap()), None);
    // Over-estimating meter: real is far below the estimate; the ratio
    // clamps at 0.25 so pressure never collapses to nothing.
    let mut over = assistant("m", StopReason::EndTurn, vec![]);
    over.usage.input_tokens = 10;
    over.estimated_input = 1000;
    log.append(&SessionEvent::AssistantMessage(over)).unwrap();
    assert_eq!(
        calibration(&store.history(log.session()).unwrap()),
        Some(0.25)
    );
    // Degenerate provider report (zero real tokens) is skipped, keeping
    // the previous usable ratio.
    let mut zero = assistant("m", StopReason::EndTurn, vec![]);
    zero.usage = Usage::default();
    zero.estimated_input = 500;
    log.append(&SessionEvent::AssistantMessage(zero)).unwrap();
    assert_eq!(
        calibration(&store.history(log.session()).unwrap()),
        Some(0.25)
    );
    // Wildly under-estimating meter clamps at 4.0.
    let mut under = assistant("m", StopReason::EndTurn, vec![]);
    under.usage.input_tokens = 100_000;
    under.estimated_input = 100;
    log.append(&SessionEvent::AssistantMessage(under)).unwrap();
    assert_eq!(
        calibration(&store.history(log.session()).unwrap()),
        Some(4.0)
    );
}

#[tokio::test]
async fn overflowing_indivisible_request_does_not_retry() {
    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::new(dir.path());
    let mut log = store.create(None).unwrap();
    log.append(&SessionEvent::RequestConfig(CallConfig {
        selection: Some(ModelSelection {
            route: "test".into(),
            model: "fake-1".into(),
        }),
        ..Default::default()
    }))
    .unwrap();
    log.append(&SessionEvent::UserMessage(UserMessage {
        intent: UserIntent::Followup,
        content: vec![ContentPart::Text {
            text: "huge".repeat(10000),
        }],
        source: None,
    }))
    .unwrap();
    let provider = Scripted::new(vec![StepOutcome::Failed {
        error: ProviderError {
            code: "CONTEXT_OVERFLOW",
            retryable: false,
            retry_after: None,
            message: "too long".into(),
        },
        partial: vec![],
    }]);
    let config = TurnConfig {
        compaction: [("test/fake-1".into(), compact_policy(1000))].into(),
        ..Default::default()
    };
    assert!(run_turn(
        &store,
        &mut log,
        &provider,
        &ToolRegistry::default(),
        &config,
        &CancellationToken::new(),
        &mut Vec::new,
        1,
        &|_| {},
        None,
    )
    .await
    .is_err());
    assert_eq!(provider.seen_contexts.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn boundary_pruning_remeasures_without_summarizing_or_splitting_tools() {
    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::new(dir.path());
    let mut log = store.create(None).unwrap();
    log.append(&SessionEvent::TurnStarted { turn: 1 }).unwrap();
    log.append(&SessionEvent::UserMessage(UserMessage {
        intent: UserIntent::Followup,
        content: vec![ContentPart::Text {
            text: "work".into(),
        }],
        source: None,
    }))
    .unwrap();
    log.append(&SessionEvent::AssistantMessage(assistant(
        "",
        StopReason::ToolUse,
        vec![("c", "Echo")],
    )))
    .unwrap();
    let output = "x".repeat(16000);
    log.append(&SessionEvent::ToolResult(ToolResult {
        call: "c".into(),
        name: "Echo".into(),
        output: output.clone(),
        content: vec![ToolResultContentPart::Text { text: output }],
        is_error: false,
        duration_ms: 0,
        tasks: None,
        plan_review: None,
        presentation: None,
    }))
    .unwrap();
    log.append(&SessionEvent::UserMessage(UserMessage {
        intent: UserIntent::Steer,
        content: vec![ContentPart::Text {
            text: "continue".into(),
        }],
        source: None,
    }))
    .unwrap();
    let provider = Scripted::new(vec![]); // Pruning alone must avoid any model call.
    let mut policy = compact_policy(165000);
    assert!(
        rness_engine::turn::compaction::measure(
            &replay(&store, log.session()).unwrap().context,
            "",
            &[]
        ) < policy.threshold_tokens
    );
    policy.retain_tokens = 1;
    let estimates = Mutex::new(Vec::new());
    assert!(rness_engine::turn::compaction::reduce_with_progress(
        &store,
        &mut log,
        &provider,
        "",
        &[],
        &policy,
        false,
        &CancellationToken::new(),
        &|progress| {
            match progress {
                rness_engine::turn::compaction::CompactionProgress::Measuring {
                    estimated_tokens,
                    threshold_tokens,
                } => {
                    assert_eq!(threshold_tokens, policy.threshold_tokens);
                    estimates.lock().unwrap().push(estimated_tokens);
                }
                _ => panic!("pruning alone should suffice"),
            }
        }
    )
    .await
    .unwrap());
    let replayed = replay(&store, log.session()).unwrap();
    assert_eq!(
        *estimates.lock().unwrap(),
        vec![policy.meter.pressure(&replayed.context, "", &[])]
    );
    assert!(rness_engine::turn::compaction::measure(&replayed.context, "", &[]) < 2000);
    assert_eq!(
        replayed
            .history
            .iter()
            .filter(|e| matches!(e.event, SessionEvent::Prune(_)))
            .count(),
        1
    );
    assert!(!replayed
        .history
        .iter()
        .any(|e| matches!(e.event, SessionEvent::Compaction(_))));
    // No TurnEnded was required: the existing writer reduced a closed step mid-turn.
    assert!(!replayed
        .history
        .iter()
        .any(|e| matches!(e.event, SessionEvent::TurnEnded { .. })));
}

#[tokio::test]
async fn cancelled_summary_does_not_write_a_checkpoint() {
    struct Cancels;
    #[async_trait]
    impl Provider for Cancels {
        fn model(&self) -> &str {
            "test"
        }
        async fn step(&self, _: StepRequest<'_>, cancel: &CancellationToken) -> StepOutcome {
            cancel.cancel();
            StepOutcome::Committed(assistant("short", StopReason::EndTurn, vec![]))
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::new(dir.path());
    let mut log = store.create(None).unwrap();
    for text in ["old".repeat(3000), "keep".into()] {
        log.append(&SessionEvent::UserMessage(UserMessage {
            intent: UserIntent::Followup,
            content: vec![ContentPart::Text { text }],
            source: None,
        }))
        .unwrap();
    }
    let mut policy = compact_policy(1000);
    policy.retain_tokens = 1;
    let cancel = CancellationToken::new();
    assert!(!rness_engine::turn::compaction::reduce(
        &store,
        &mut log,
        &Cancels,
        "",
        &[],
        &policy,
        false,
        &cancel
    )
    .await
    .unwrap());
    assert!(cancel.is_cancelled());
    assert!(!store
        .history(log.session())
        .unwrap()
        .iter()
        .any(|e| matches!(e.event, SessionEvent::Compaction(_))));
}

// -- scripted provider -----------------------------------------------------

/// Plays a fixed sequence of step outcomes; records the contexts it saw.
struct Scripted {
    steps: Mutex<Vec<StepOutcome>>,
    seen_contexts: Mutex<Vec<usize>>, // turn counts per request, for steering asserts
    seen_texts: Mutex<Vec<String>>,   // flattened user text per request
}

impl Scripted {
    fn new(steps: Vec<StepOutcome>) -> Self {
        Self {
            steps: Mutex::new(steps),
            seen_contexts: Mutex::new(vec![]),
            seen_texts: Mutex::new(vec![]),
        }
    }
}

#[async_trait]
impl Provider for Scripted {
    fn model(&self) -> &str {
        "fake-1"
    }
    async fn step(&self, request: StepRequest<'_>, _cancel: &CancellationToken) -> StepOutcome {
        let context = request.context;
        self.seen_contexts.lock().unwrap().push(context.turns.len());
        let texts: Vec<String> = context
            .turns
            .iter()
            .filter_map(|t| match t {
                rness_engine::session::projection::ModelTurn::User { content } => {
                    content.iter().find_map(|p| match p {
                        ContentPart::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                }
                _ => None,
            })
            .collect();
        self.seen_texts.lock().unwrap().push(texts.join("|"));
        self.steps.lock().unwrap().remove(0)
    }
}

fn assistant(text: &str, stop: StopReason, tool_calls: Vec<(&str, &str)>) -> AssistantMessage {
    let mut content = vec![ContentPart::Text { text: text.into() }];
    for (call, name) in tool_calls {
        content.push(ContentPart::ToolUse {
            call: call.into(),
            name: name.into(),
            args: serde_json::json!({}),
        });
    }
    AssistantMessage {
        model: "fake-1".into(),
        content,
        stop,
        usage: Usage {
            input_tokens: 1,
            output_tokens: 1,
            ..Default::default()
        },
        estimated_input: 0,
        chunks: vec![TimedChunk {
            ms: 1,
            delta: ChunkDelta::Text { t: text.into() },
        }],
    }
}

struct Echo;
#[async_trait]
impl Tool for Echo {
    fn name(&self) -> &str {
        "Echo"
    }
    async fn execute(&self, _args: serde_json::Value) -> Result<String, String> {
        Ok("echo-output".into())
    }
}

fn no_steers() -> impl FnMut() -> Vec<Pending> + Send {
    Vec::new
}

#[tokio::test]
async fn max_tokens_stop_with_tool_use_dispatches_and_continues() {
    // A provider can truncate mid tool-call (hitting the output limit
    // while still streaming a `tool_use` block). Anthropic requires every
    // `tool_use` to have a matching `tool_result` in the very next
    // message, so this must run the tool — not be treated as a terminal
    // stop, which would leave a dangling `tool_use` that corrupts replay.
    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::new(dir.path());
    let mut log = store.create(None).unwrap();
    let provider = Scripted::new(vec![
        StepOutcome::Committed(assistant(
            "truncated",
            StopReason::MaxTokens,
            vec![("cut-off", "Echo")],
        )),
        StepOutcome::Committed(assistant("done", StopReason::EndTurn, vec![])),
    ]);
    let tools = ToolRegistry::default();
    tools.register(Arc::new(Echo));
    let outcome = run_turn(
        &store,
        &mut log,
        &provider,
        &tools,
        &TurnConfig::default(),
        &CancellationToken::new(),
        &mut no_steers(),
        1,
        &|_| {},
        None,
    )
    .await
    .unwrap();
    assert_eq!(outcome, TurnOutcome::Completed);
    let history = store.history(log.session()).unwrap();
    assert!(history.iter().any(|event| matches!(&event.event,
        SessionEvent::ToolResult(result) if result.call == "cut-off")));
    let context = replay(&store, log.session()).unwrap().context;
    let rendered = serde_json::to_value(&context.turns).unwrap();
    // The tool_use turn must be immediately followed by its tool_result
    // turn — no terminal-stop short-circuit in between.
    assert!(rendered.as_array().unwrap().windows(2).any(|pair| {
        pair[0]["Assistant"]["content"].as_array().is_some_and(|c| {
            c.iter()
                .any(|p| p["call"] == "cut-off" && p["kind"] == "tool_use")
        }) && pair[1]["ToolResults"]["results"]
            .as_array()
            .is_some_and(|r| r.iter().any(|res| res["call"] == "cut-off"))
    }));
}

/// Plan P1-B: a step derives its request context once. A tool-less step
/// replays once (with or without a no-op compaction policy); a step whose
/// reduce appends a prune replays twice. The request still sees every
/// event committed before it (the prune and the user message).
#[tokio::test]
async fn tool_less_step_replays_once_and_twice_with_a_prune() {
    async fn turn(
        store: &SessionStore,
        log: &mut rness_engine::session::log::SessionLog,
        config: &TurnConfig,
        turn_no: u32,
    ) -> u64 {
        let provider = Scripted::new(vec![StepOutcome::Committed(assistant(
            "done",
            StopReason::EndTurn,
            vec![],
        ))]);
        log.append(&SessionEvent::UserMessage(UserMessage {
            intent: UserIntent::Followup,
            content: vec![ContentPart::Text {
                text: format!("ask {turn_no}"),
            }],
            source: None,
        }))
        .unwrap();
        let before = store.replay_count();
        let outcome = run_turn(
            store,
            log,
            &provider,
            &ToolRegistry::default(),
            config,
            &CancellationToken::new(),
            &mut no_steers(),
            turn_no,
            &|_| {},
            None,
        )
        .await
        .unwrap();
        assert_eq!(outcome, TurnOutcome::Completed);
        let seen = provider.seen_texts.lock().unwrap();
        assert!(
            seen.last().unwrap().contains(&format!("ask {turn_no}")),
            "stale request context: {seen:?}"
        );
        store.replay_count() - before
    }

    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::new(dir.path());
    let mut log = store.create(None).unwrap();
    assert_eq!(turn(&store, &mut log, &TurnConfig::default(), 1).await, 1);

    let mut policy = compact_policy(165000);
    policy.retain_tokens = 1;
    let with_policy = TurnConfig {
        compaction: [("default".to_string(), policy)].into(),
        ..Default::default()
    };
    assert_eq!(
        turn(&store, &mut log, &with_policy, 2).await,
        1,
        "no-op reduce"
    );

    // An oversized, closed tool round trip: the next step's reduce prunes it.
    log.append(&SessionEvent::AssistantMessage(assistant(
        "",
        StopReason::ToolUse,
        vec![("big", "Echo")],
    )))
    .unwrap();
    let output = "x".repeat(16000);
    log.append(&SessionEvent::ToolResult(ToolResult {
        call: "big".into(),
        name: "Echo".into(),
        output: output.clone(),
        content: vec![ToolResultContentPart::Text { text: output }],
        is_error: false,
        duration_ms: 0,
        tasks: None,
        plan_review: None,
        presentation: None,
    }))
    .unwrap();
    log.append(&SessionEvent::AssistantMessage(assistant(
        "ok",
        StopReason::EndTurn,
        vec![],
    )))
    .unwrap();
    assert_eq!(
        turn(&store, &mut log, &with_policy, 3).await,
        2,
        "prune step"
    );
    let replayed = replay(&store, log.session()).unwrap();
    assert!(replayed
        .history
        .iter()
        .any(|e| matches!(e.event, SessionEvent::Prune(_))));
}

#[tokio::test]
async fn max_tokens_stop_without_tool_use_completes_the_turn() {
    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::new(dir.path());
    let mut log = store.create(None).unwrap();
    let provider = Scripted::new(vec![StepOutcome::Committed(assistant(
        "truncated text",
        StopReason::MaxTokens,
        vec![],
    ))]);
    let tools = ToolRegistry::default();
    let outcome = run_turn(
        &store,
        &mut log,
        &provider,
        &tools,
        &TurnConfig::default(),
        &CancellationToken::new(),
        &mut no_steers(),
        1,
        &|_| {},
        None,
    )
    .await
    .unwrap();
    assert_eq!(outcome, TurnOutcome::Completed);
}

// -- tests -----------------------------------------------------------------

struct RestrictedRequest(AtomicUsize);

#[async_trait]
impl Provider for RestrictedRequest {
    fn model(&self) -> &str {
        "restricted-test"
    }
    async fn step(&self, request: StepRequest<'_>, _: &CancellationToken) -> StepOutcome {
        assert!(request.system.ends_with("Only review"));
        assert!(request.tools.is_empty());
        if self.0.fetch_add(1, Ordering::SeqCst) > 0 {
            return StepOutcome::Committed(assistant("done", StopReason::EndTurn, vec![]));
        }
        StepOutcome::Committed(assistant(
            "try forbidden",
            StopReason::ToolUse,
            vec![("denied", "Echo")],
        ))
    }
}

#[tokio::test]
async fn base_prompt_precedes_role_instructions_and_may_be_empty() {
    struct Captures(std::sync::Mutex<Vec<String>>);
    #[async_trait]
    impl Provider for Captures {
        fn model(&self) -> &str {
            "test"
        }
        async fn step(&self, request: StepRequest<'_>, _: &CancellationToken) -> StepOutcome {
            self.0.lock().unwrap().push(request.system.to_owned());
            StepOutcome::Committed(assistant("ok", StopReason::EndTurn, vec![]))
        }
    }
    for (base, role, expected) in [
        ("Base.", true, "Base.\n\nOnly review"),
        ("", true, "Only review"),
        ("Base.", false, "Base."),
        ("", false, ""),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let mut log = store.create(None).unwrap();
        if role {
            log.append(&SessionEvent::RequestConfig(CallConfig {
                agent: Some(AgentSnapshot {
                    name: "reviewer".into(),
                    instructions: "Only review".into(),
                    tools: None,
                }),
                ..Default::default()
            }))
            .unwrap();
        }
        log.append(&SessionEvent::UserMessage(UserMessage {
            intent: UserIntent::Followup,
            content: vec![ContentPart::Text { text: "hi".into() }],
            source: None,
        }))
        .unwrap();
        let provider = Captures(Default::default());
        let config = TurnConfig {
            system: base.into(),
            ..Default::default()
        };
        run_turn(
            &store,
            &mut log,
            &provider,
            &ToolRegistry::default(),
            &config,
            &CancellationToken::new(),
            &mut no_steers(),
            1,
            &|_| {},
            None,
        )
        .await
        .unwrap();
        assert_eq!(provider.0.lock().unwrap().as_slice(), [expected]);
    }
}

#[tokio::test]
async fn sections_follow_tool_usability_and_sit_after_role_instructions() {
    use rness_engine::prompt::PromptSection;
    use rness_engine::tools::exposure::{Exposure, Mode};
    struct Captures(std::sync::Mutex<Vec<String>>);
    #[async_trait]
    impl Provider for Captures {
        fn model(&self) -> &str {
            "test"
        }
        async fn step(&self, request: StepRequest<'_>, _: &CancellationToken) -> StepOutcome {
            self.0.lock().unwrap().push(request.system.to_owned());
            StepOutcome::Committed(assistant("ok", StopReason::EndTurn, vec![]))
        }
    }
    let section = |name: &str, order, tools: &[&str]| PromptSection {
        name: name.into(),
        order,
        tools: tools.iter().map(|t| t.to_string()).collect(),
        text: format!("<{name}>"),
    };
    let sections = vec![
        section("echo", 1000, &["Echo"]),
        section("always", 500, &[]),
        section("absent", 0, &["NotRegistered"]),
        section("workflow", 2600, &["workflow"]),
    ];
    // (role tool allowlist, deferred Echo, exposure mode, expected system)
    let cases: [(Option<Vec<String>>, bool, Mode, &str); 5] = [
        (None, false, Mode::Native, "B\n\nROLE\n\n<always>\n\n<echo>"),
        (Some(vec![]), false, Mode::Native, "B\n\nROLE\n\n<always>"),
        (None, true, Mode::Native, "B\n\nROLE\n\n<always>"),
        (None, false, Mode::Ptc, "B\n\nROLE\n\n<always>\n\n<echo>"),
        (None, true, Mode::Ptc, "B\n\nROLE\n\n<always>\n\n<echo>"),
    ];
    for (allow, deferred, mode, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let mut log = store.create(None).unwrap();
        log.append(&SessionEvent::RequestConfig(CallConfig {
            agent: Some(AgentSnapshot {
                name: "r".into(),
                instructions: "ROLE".into(),
                tools: allow.clone(),
            }),
            ..Default::default()
        }))
        .unwrap();
        log.append(&SessionEvent::UserMessage(UserMessage {
            intent: UserIntent::Followup,
            content: vec![ContentPart::Text { text: "hi".into() }],
            source: None,
        }))
        .unwrap();
        let tools = ToolRegistry::default();
        tools.register(Arc::new(Echo));
        if deferred {
            tools.defer(["Echo".to_string()]);
        }
        let provider = Captures(Default::default());
        let config = TurnConfig {
            system: "B".into(),
            sections: sections.clone(),
            tool_exposure: Exposure {
                mode: mode.clone(),
                deferred: vec![],
            },
            ..Default::default()
        };
        run_turn(
            &store,
            &mut log,
            &provider,
            &tools,
            &config,
            &CancellationToken::new(),
            &mut no_steers(),
            1,
            &|_| {},
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            provider.0.lock().unwrap().as_slice(),
            [expected],
            "allow={allow:?} deferred={deferred} mode={mode:?}"
        );
    }
}

#[tokio::test]
async fn tool_owned_sections_follow_their_tool_and_config_can_replace_them() {
    use rness_engine::prompt::{PromptSection, ToolPrompt};
    struct Guided;
    #[async_trait]
    impl rness_engine::tools::Tool for Guided {
        fn name(&self) -> &str {
            "Guided"
        }
        fn prompt_section(&self) -> Option<ToolPrompt> {
            Some(ToolPrompt {
                order: 10,
                text: "<guided>".into(),
            })
        }
        async fn execute(&self, _: serde_json::Value) -> Result<String, String> {
            Ok(String::new())
        }
    }
    struct Captures(std::sync::Mutex<Vec<String>>);
    #[async_trait]
    impl Provider for Captures {
        fn model(&self) -> &str {
            "test"
        }
        async fn step(&self, request: StepRequest<'_>, _: &CancellationToken) -> StepOutcome {
            self.0.lock().unwrap().push(request.system.to_owned());
            StepOutcome::Committed(assistant("ok", StopReason::EndTurn, vec![]))
        }
    }
    let late = PromptSection {
        name: "late".into(),
        order: 20,
        tools: vec![],
        text: "<late>".into(),
    };
    let reworded = PromptSection {
        name: "tool:Guided".into(),
        order: 30,
        tools: vec!["Guided".into()],
        text: "<reworded>".into(),
    };
    // (role allowlist, deferred, config sections, expected system)
    let cases: [(Option<Vec<String>>, bool, Vec<PromptSection>, &str); 4] = [
        (None, false, vec![late.clone()], "B\n\n<guided>\n\n<late>"),
        (Some(vec![]), false, vec![late.clone()], "B\n\n<late>"),
        (None, true, vec![late.clone()], "B\n\n<late>"),
        (
            None,
            false,
            vec![late.clone(), reworded],
            "B\n\n<late>\n\n<reworded>",
        ),
    ];
    for (allow, deferred, sections, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let mut log = store.create(None).unwrap();
        log.append(&SessionEvent::RequestConfig(CallConfig {
            tool_ceiling: allow.clone(),
            ..Default::default()
        }))
        .unwrap();
        log.append(&SessionEvent::UserMessage(UserMessage {
            intent: UserIntent::Followup,
            content: vec![ContentPart::Text { text: "hi".into() }],
            source: None,
        }))
        .unwrap();
        let tools = ToolRegistry::default();
        tools.register(Arc::new(Guided));
        if deferred {
            tools.defer(["Guided".to_string()]);
        }
        let provider = Captures(Default::default());
        let config = TurnConfig {
            system: "B".into(),
            sections,
            ..Default::default()
        };
        run_turn(
            &store,
            &mut log,
            &provider,
            &tools,
            &config,
            &CancellationToken::new(),
            &mut no_steers(),
            1,
            &|_| {},
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            provider.0.lock().unwrap().as_slice(),
            [expected],
            "allow={allow:?} deferred={deferred}"
        );
    }
}

#[tokio::test]
async fn agent_instructions_and_ceiling_apply_to_schema_and_dispatch() {
    for ceiling in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let mut log = store.create(None).unwrap();
        log.append(&SessionEvent::RequestConfig(CallConfig {
            tool_ceiling: ceiling.then(Vec::new),
            agent: Some(AgentSnapshot {
                name: "reviewer".into(),
                instructions: "Only review".into(),
                tools: if ceiling { None } else { Some(vec![]) },
            }),
            ..Default::default()
        }))
        .unwrap();
        log.append(&SessionEvent::UserMessage(UserMessage {
            intent: UserIntent::Followup,
            content: vec![ContentPart::Text {
                text: "review".into(),
            }],
            source: None,
        }))
        .unwrap();
        let tools = ToolRegistry::default();
        tools.register(Arc::new(Echo));
        run_turn(
            &store,
            &mut log,
            &RestrictedRequest(AtomicUsize::new(0)),
            &tools,
            &TurnConfig::default(),
            &CancellationToken::new(),
            &mut no_steers(),
            1,
            &|_| {},
            None,
        )
        .await
        .unwrap();
        let history = store.history(log.session()).unwrap();
        assert!(history.iter().any(
            |event| matches!(&event.event, SessionEvent::ToolResult(result) if result.is_error)
        ));
    }
}

#[tokio::test]
async fn tasks_commit_in_model_order_and_survive_compaction_and_resume() {
    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::new(dir.path());
    let mut log = store.create(None).unwrap();
    let sid = log.session().clone();
    let tasks = |content: &str| serde_json::json!({"tasks":[{"id":"one","content":content,"status":"in_progress"}]});
    let mut message = assistant("tracking", StopReason::ToolUse, vec![]);
    for (call, content) in [("a", "first"), ("b", "second")] {
        let mut args = tasks(content);
        if call == "b" {
            // Models sometimes send the array as a JSON string; the
            // dispatcher decodes it against the schema.
            args["tasks"] = serde_json::Value::String(args["tasks"].to_string());
        }
        message.content.push(ContentPart::ToolUse {
            call: call.into(),
            name: "TaskWrite".into(),
            args,
        });
    }
    let provider = Scripted::new(vec![
        StepOutcome::Committed(message),
        StepOutcome::Committed(assistant("done", StopReason::EndTurn, vec![])),
    ]);
    let tools = ToolRegistry::default();
    tools.register(Arc::new(rness_engine::tasks::TaskWrite(Default::default())));
    run_turn(
        &store,
        &mut log,
        &provider,
        &tools,
        &TurnConfig::default(),
        &CancellationToken::new(),
        &mut no_steers(),
        1,
        &|_| {},
        None,
    )
    .await
    .unwrap();
    let history = store.history(&sid).unwrap();
    let results: Vec<_> = history
        .iter()
        .filter_map(|env| match &env.event {
            SessionEvent::ToolResult(result) => Some(result),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].tasks.as_ref().unwrap().tasks[0].content, "first");
    assert_eq!(
        TaskSnapshot::from_history(&history).tasks[0].content,
        "second"
    );
    log.append(&SessionEvent::Compaction(Compaction {
        replaces: history.iter().skip(1).map(|env| env.id.clone()).collect(),
        summary: "compacted".into(),
        model: "test".into(),
    }))
    .unwrap();
    let fork_at = history
        .iter()
        .find(|env| matches!(&env.event, SessionEvent::ToolResult(result) if result.call == "a"))
        .unwrap()
        .id
        .clone();
    drop(log);
    let reopened = SessionStore::new(dir.path());
    let child = reopened.fork(&sid, Some(fork_at)).unwrap();
    assert_eq!(
        TaskSnapshot::from_history(&reopened.history(child.session()).unwrap()).tasks[0].content,
        "first"
    );
    assert_eq!(
        TaskSnapshot::from_history(&replay(&reopened, &sid).unwrap().history).tasks[0].content,
        "second"
    );
    let other = reopened.create(None).unwrap();
    assert!(
        TaskSnapshot::from_history(&reopened.history(other.session()).unwrap())
            .tasks
            .is_empty()
    );
}

#[tokio::test]
async fn final_tool_result_notifies_after_persistence_without_another_model_step() {
    use rness_protocol::frames::Frame;
    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::new(dir.path());
    let mut log = store.create(None).unwrap();
    let provider = Scripted::new(vec![StepOutcome::Committed(assistant(
        "calling",
        StopReason::ToolUse,
        vec![("last", "Echo")],
    ))]);
    let tools = ToolRegistry::default();
    tools.register(Arc::new(Echo));
    let observed = Mutex::new(false);
    let cancel = CancellationToken::new();
    let frames = |frame| {
        if let Frame::HistoryChanged { session } = frame {
            let history = replay(&store, &session).unwrap().history;
            assert!(history.iter().any(|event| matches!(&event.event, SessionEvent::ToolResult(result) if result.call == "last")));
            *observed.lock().unwrap() = true;
            cancel.cancel();
        }
    };
    let outcome = run_turn(
        &store,
        &mut log,
        &provider,
        &tools,
        &TurnConfig::default(),
        &cancel,
        &mut no_steers(),
        1,
        &frames,
        None,
    )
    .await
    .unwrap();
    assert_eq!(outcome, TurnOutcome::Cancelled);
    assert!(
        *observed.lock().unwrap(),
        "final tool result did not trigger history/card refresh"
    );
}

#[tokio::test]
async fn tool_roundtrips_continue_beyond_fifty_model_requests() {
    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::new(dir.path());
    let mut log = store.create(None).unwrap();
    let mut steps: Vec<_> = (0..60)
        .map(|index| {
            StepOutcome::Committed(assistant(
                "calling",
                StopReason::ToolUse,
                vec![(&format!("call-{index}"), "Echo")],
            ))
        })
        .collect();
    steps.push(StepOutcome::Committed(assistant(
        "done",
        StopReason::EndTurn,
        vec![],
    )));
    let provider = Scripted::new(steps);
    let tools = ToolRegistry::default();
    tools.register(Arc::new(Echo));
    let outcome = run_turn(
        &store,
        &mut log,
        &provider,
        &tools,
        &TurnConfig::default(),
        &CancellationToken::new(),
        &mut no_steers(),
        1,
        &|_| {},
        None,
    )
    .await
    .unwrap();
    assert_eq!(outcome, TurnOutcome::Completed);
    assert_eq!(provider.seen_contexts.lock().unwrap().len(), 61);
    assert!(provider.steps.lock().unwrap().is_empty());
    let history = store.history(log.session()).unwrap();
    assert_eq!(
        history
            .iter()
            .filter(|event| matches!(event.event, SessionEvent::ToolResult(_)))
            .count(),
        60
    );
    assert!(matches!(&history[history.len() - 2].event,
        SessionEvent::AssistantMessage(message) if message.stop == StopReason::EndTurn));
    assert!(matches!(
        history.last().unwrap().event,
        SessionEvent::TurnEnded {
            outcome: TurnOutcome::Completed,
            ..
        }
    ));
}

#[tokio::test]
async fn tool_roundtrip_turn_commits_and_replays() {
    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::new(dir.path());
    let mut log = store.create(None).unwrap();
    let sid = log.session().clone();
    log.append(&SessionEvent::UserMessage(UserMessage {
        intent: UserIntent::Followup,
        content: vec![ContentPart::Text {
            text: "run the tool".into(),
        }],
        source: None,
    }))
    .unwrap();

    let provider = Scripted::new(vec![
        StepOutcome::Committed(assistant(
            "calling",
            StopReason::ToolUse,
            vec![("c1", "Echo")],
        )),
        StepOutcome::Committed(assistant("done", StopReason::EndTurn, vec![])),
    ]);
    let mut tools = ToolRegistry::default();
    tools.register(Arc::new(Echo));

    let mut steers = no_steers();
    let outcome = run_turn(
        &store,
        &mut log,
        &provider,
        &tools,
        &TurnConfig::default(),
        &CancellationToken::new(),
        &mut steers,
        1,
        &|_| {},
        None,
    )
    .await
    .unwrap();
    assert_eq!(outcome, TurnOutcome::Completed);
    drop(log);

    // The log tells the whole story, in order.
    let replayed = replay(&store, &sid).unwrap();
    let kinds: Vec<&str> = replayed
        .history
        .iter()
        .map(|e| match &e.event {
            SessionEvent::ToolsActivated { .. } => "tools-activated",
            SessionEvent::ProgramToolStarted { .. } => "program-started",
            SessionEvent::ProgramToolResult { .. } => "program-result",
            SessionEvent::Header(_) => "header",
            SessionEvent::UserMessage(_) => "user",
            SessionEvent::TurnStarted { .. } => "turn+",
            SessionEvent::AssistantMessage(_) => "assistant",
            SessionEvent::ToolResult(_) => "tool",
            SessionEvent::TurnEnded { .. } => "turn-",
            SessionEvent::AssistantAttempt(_) => "attempt",
            SessionEvent::CompactionRequest { .. } => "compaction-request",
            SessionEvent::CompactionStarted { .. } => "compaction+",
            SessionEvent::CompactionFinished { .. } => "compaction-",
            SessionEvent::Compaction(_) => "compaction",
            SessionEvent::Prune(_) => "prune",
            SessionEvent::PlanMode { .. } => "plan",
            SessionEvent::RequestConfig(_) => "config",
            SessionEvent::HookInvoked(_) => "hook-invoked",
            SessionEvent::HookResult(_) => "hook-result",
            SessionEvent::Title(_) => "title",
            SessionEvent::Repair(_) => "repair",
            SessionEvent::Unknown(_) => "unknown",
        })
        .collect();
    assert_eq!(
        kinds,
        vec![
            "header",
            "user",
            "turn+",
            "assistant",
            "tool",
            "assistant",
            "turn-"
        ]
    );
    // Second request saw: user, assistant, tool_results (3 turns).
    assert_eq!(*provider.seen_contexts.lock().unwrap(), vec![1, 3]);
    // Model context includes the tool result round trip.
    assert_eq!(replayed.context.turns.len(), 4);
}

#[tokio::test]
async fn steer_lands_before_next_step() {
    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::new(dir.path());
    let mut log = store.create(None).unwrap();
    log.append(&SessionEvent::UserMessage(UserMessage {
        intent: UserIntent::Followup,
        content: vec![ContentPart::Text {
            text: "start".into(),
        }],
        source: None,
    }))
    .unwrap();

    let provider = Scripted::new(vec![
        StepOutcome::Committed(assistant(
            "step1",
            StopReason::ToolUse,
            vec![("c1", "Echo")],
        )),
        StepOutcome::Committed(assistant("step2", StopReason::EndTurn, vec![])),
    ]);
    let mut tools = ToolRegistry::default();
    tools.register(Arc::new(Echo));

    // A steer arrives after the first step has been consumed.
    let calls = AtomicUsize::new(0);
    let mut steers = move || {
        if calls.fetch_add(1, Ordering::Relaxed) == 1 {
            vec![Pending {
                source: None,
                intent: UserIntent::Steer,
                content: vec![ContentPart::Text {
                    text: "actually stop".into(),
                }],
            }]
        } else {
            vec![]
        }
    };

    run_turn(
        &store,
        &mut log,
        &provider,
        &tools,
        &TurnConfig::default(),
        &CancellationToken::new(),
        &mut steers,
        1,
        &|_| {},
        None,
    )
    .await
    .unwrap();

    // First request: no steer. Second request: steer text present.
    let seen = provider.seen_texts.lock().unwrap();
    assert_eq!(seen[0], "start");
    assert_eq!(seen[1], "start|actually stop");
}

#[tokio::test]
async fn retryable_failure_becomes_attempt_then_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::new(dir.path());
    let mut log = store.create(None).unwrap();
    let sid = log.session().clone();
    log.append(&SessionEvent::UserMessage(UserMessage {
        intent: UserIntent::Followup,
        content: vec![ContentPart::Text { text: "go".into() }],
        source: None,
    }))
    .unwrap();

    let provider = Scripted::new(vec![
        StepOutcome::Failed {
            error: ProviderError {
                code: "PROVIDER",
                retry_after: None,
                message: "overloaded".into(),
                retryable: true,
            },
            partial: vec![TimedChunk {
                ms: 5,
                delta: ChunkDelta::Text { t: "par".into() },
            }],
        },
        StepOutcome::Committed(assistant("ok", StopReason::EndTurn, vec![])),
    ]);
    let mut steers = no_steers();
    let outcome = run_turn(
        &store,
        &mut log,
        &provider,
        &ToolRegistry::default(),
        &TurnConfig::default(),
        &CancellationToken::new(),
        &mut steers,
        1,
        &|_| {},
        None,
    )
    .await
    .unwrap();
    assert_eq!(outcome, TurnOutcome::Completed);
    drop(log);

    let replayed = replay(&store, &sid).unwrap();
    // Attempt preserved in history, absent from model context.
    assert!(replayed
        .history
        .iter()
        .any(|e| matches!(e.event, SessionEvent::AssistantAttempt(_))));
    assert_eq!(replayed.context.turns.len(), 2); // user + committed assistant
}

#[tokio::test]
async fn non_retryable_failure_fails_turn_but_commits_trace() {
    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::new(dir.path());
    let mut log = store.create(None).unwrap();
    let sid = log.session().clone();
    log.append(&SessionEvent::UserMessage(UserMessage {
        intent: UserIntent::Followup,
        content: vec![ContentPart::Text { text: "go".into() }],
        source: None,
    }))
    .unwrap();

    let provider = Scripted::new(vec![StepOutcome::Failed {
        error: ProviderError {
            code: "PROVIDER",
            retry_after: None,
            message: "invalid api key".into(),
            retryable: false,
        },
        partial: vec![],
    }]);
    let mut steers = no_steers();
    let result = run_turn(
        &store,
        &mut log,
        &provider,
        &ToolRegistry::default(),
        &TurnConfig::default(),
        &CancellationToken::new(),
        &mut steers,
        1,
        &|_| {},
        None,
    )
    .await;
    assert!(matches!(
        result,
        Err(TurnError::ModelExhausted { attempts: 1, .. })
    ));
    drop(log);

    // turn/ended(failed) + the attempt are in the log.
    let history = replay(&store, &sid).unwrap().history;
    assert!(history.iter().any(|e| matches!(
        e.event,
        SessionEvent::TurnEnded {
            outcome: TurnOutcome::Failed,
            ..
        }
    )));
}

#[tokio::test]
async fn cancellation_mid_stream_preserves_partial() {
    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::new(dir.path());
    let mut log = store.create(None).unwrap();
    let sid = log.session().clone();
    log.append(&SessionEvent::UserMessage(UserMessage {
        intent: UserIntent::Followup,
        content: vec![ContentPart::Text { text: "go".into() }],
        source: None,
    }))
    .unwrap();

    let provider = Scripted::new(vec![StepOutcome::Cancelled {
        partial: vec![TimedChunk {
            ms: 9,
            delta: ChunkDelta::Text {
                t: "half a tho".into(),
            },
        }],
    }]);
    let mut steers = no_steers();
    let outcome = run_turn(
        &store,
        &mut log,
        &provider,
        &ToolRegistry::default(),
        &TurnConfig::default(),
        &CancellationToken::new(),
        &mut steers,
        1,
        &|_| {},
        None,
    )
    .await
    .unwrap();
    assert_eq!(outcome, TurnOutcome::Cancelled);
    drop(log);

    let replayed = replay(&store, &sid).unwrap();
    // Stream recordings stay on disk; the cached history elides them.
    let on_disk = rness_engine::session::log::read_session(store.root(), &sid).unwrap();
    let attempt = on_disk
        .iter()
        .find_map(|e| match &e.event {
            SessionEvent::AssistantAttempt(a) => Some(a),
            _ => None,
        })
        .expect("cancelled attempt preserved");
    assert_eq!(attempt.outcome, AttemptOutcome::Cancelled);
    assert_eq!(attempt.chunks.len(), 1);
    assert!(replayed.history.iter().any(|e| matches!(&e.event,
        SessionEvent::AssistantAttempt(a) if a.chunks.is_empty())));
    // Model context untouched by the dead stream.
    assert_eq!(replayed.context.turns.len(), 1);
}

// ── loop hook tests ───────────────────────────────────────────────────

mod loop_hooks_tests {
    use super::*;
    use rness_engine::turn::hooks::*;

    struct ScriptedLoop {
        pre_step: Mutex<Vec<PreStepDecision>>,
        turn_stopping: Mutex<Vec<TurnStoppingAction>>,
        request_error: Mutex<Vec<RequestErrorAction>>,
        log: Mutex<Vec<String>>,
    }
    impl ScriptedLoop {
        fn new() -> Self {
            Self {
                pre_step: Mutex::new(Vec::new()),
                turn_stopping: Mutex::new(Vec::new()),
                request_error: Mutex::new(Vec::new()),
                log: Mutex::new(Vec::new()),
            }
        }
    }
    #[async_trait]
    impl LoopHooks for ScriptedLoop {
        async fn pre_step(
            &self,
            ev: &LoopEvent,
            _: &CancellationToken,
        ) -> Result<PreStepDecision, String> {
            self.log
                .lock()
                .unwrap()
                .push(format!("pre_step:{}:{}", ev.turn, ev.step));
            Ok(self.pre_step.lock().unwrap().pop().unwrap_or_default())
        }
        async fn request(&self, ev: &LoopEvent, _: &CancellationToken) -> Result<(), String> {
            self.log
                .lock()
                .unwrap()
                .push(format!("request:{}:{}", ev.turn, ev.step));
            Ok(())
        }
        async fn request_error(
            &self,
            ev: &LoopEvent,
            err: &RequestError,
            _: &CancellationToken,
        ) -> Result<RequestErrorAction, String> {
            self.log.lock().unwrap().push(format!(
                "request_error:{}:{}:{}",
                ev.turn, ev.step, err.code
            ));
            Ok(self.request_error.lock().unwrap().pop().unwrap_or_default())
        }
        async fn turn_stopping(
            &self,
            ev: &LoopEvent,
            stop: &rness_engine::turn::hooks::TurnStop,
            _: &CancellationToken,
        ) -> Result<TurnStoppingAction, String> {
            self.log.lock().unwrap().push(format!(
                "turn_stopping:{}:{}:{:?}",
                ev.turn, ev.step, stop.stop
            ));
            Ok(self.turn_stopping.lock().unwrap().pop().unwrap_or_default())
        }
    }

    #[tokio::test]
    async fn pre_step_reject_ends_turn_without_model_call() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let mut log = store.create(None).unwrap();
        log.append(&SessionEvent::UserMessage(UserMessage {
            intent: UserIntent::Followup,
            content: vec![ContentPart::Text { text: "hi".into() }],
            source: None,
        }))
        .unwrap();
        let provider = Scripted::new(vec![
            // Should never be reached.
            StepOutcome::Committed(assistant("never", StopReason::EndTurn, vec![])),
        ]);
        let hooks = ScriptedLoop::new();
        hooks.pre_step.lock().unwrap().push(PreStepDecision::Reject);
        let outcome = run_turn(
            &store,
            &mut log,
            &provider,
            &ToolRegistry::default(),
            &TurnConfig::default(),
            &CancellationToken::new(),
            &mut no_steers(),
            1,
            &|_| {},
            Some(&hooks),
        )
        .await
        .unwrap();
        assert_eq!(outcome, TurnOutcome::Completed);
        assert_eq!(
            provider.seen_contexts.lock().unwrap().len(),
            0,
            "model should not be called"
        );
        assert_eq!(hooks.log.lock().unwrap().as_slice(), &["pre_step:1:1"]);
    }

    #[tokio::test]
    async fn pre_step_inject_messages_visible_to_model() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let mut log = store.create(None).unwrap();
        log.append(&SessionEvent::UserMessage(UserMessage {
            intent: UserIntent::Followup,
            content: vec![ContentPart::Text { text: "hi".into() }],
            source: None,
        }))
        .unwrap();
        let provider = Scripted::new(vec![StepOutcome::Committed(assistant(
            "ok",
            StopReason::EndTurn,
            vec![],
        ))]);
        let hooks = ScriptedLoop::new();
        hooks
            .pre_step
            .lock()
            .unwrap()
            .push(PreStepDecision::EnterWithMessages {
                messages: vec![
                    "injected context".into(),
                    rness_engine::turn::hooks::HookMessage {
                        text: "tagged".into(),
                        tag: Some("time".into()),
                    },
                ],
            });
        let outcome = run_turn(
            &store,
            &mut log,
            &provider,
            &ToolRegistry::default(),
            &TurnConfig::default(),
            &CancellationToken::new(),
            &mut no_steers(),
            1,
            &|_| {},
            Some(&hooks),
        )
        .await
        .unwrap();
        assert_eq!(outcome, TurnOutcome::Completed);
        // The injected message should appear in model context.
        let texts = provider.seen_texts.lock().unwrap();
        assert!(
            texts[0].contains("injected context"),
            "model should see injected text: {}",
            texts[0]
        );
        assert!(
            texts[0].contains("tagged"),
            "tagged hook text reaches the model: {}",
            texts[0]
        );
        drop(texts);
        // Tags persist on the durable source; untagged stays None.
        let tags: Vec<_> = store
            .history(log.session())
            .unwrap()
            .into_iter()
            .filter_map(|e| match std::sync::Arc::unwrap_or_clone(e).event {
                SessionEvent::UserMessage(UserMessage {
                    source: Some(rness_protocol::events::MessageSource::Hook { tag, .. }),
                    ..
                }) => Some(tag),
                _ => None,
            })
            .collect();
        assert_eq!(tags, vec![None, Some("time".to_string())]);
    }

    #[tokio::test]
    async fn turn_stopping_continue_extends_turn() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let mut log = store.create(None).unwrap();
        log.append(&SessionEvent::UserMessage(UserMessage {
            intent: UserIntent::Followup,
            content: vec![ContentPart::Text { text: "hi".into() }],
            source: None,
        }))
        .unwrap();
        let provider = Scripted::new(vec![
            StepOutcome::Committed(assistant("first", StopReason::EndTurn, vec![])),
            StepOutcome::Committed(assistant("second", StopReason::EndTurn, vec![])),
        ]);
        let hooks = ScriptedLoop::new();
        // First turn_stopping: continue with a message. Second: stop.
        hooks
            .turn_stopping
            .lock()
            .unwrap()
            .push(TurnStoppingAction::Stop);
        hooks
            .turn_stopping
            .lock()
            .unwrap()
            .push(TurnStoppingAction::Continue {
                messages: vec!["keep going".into()],
            });
        // Note: pop() takes the last element, so Continue is first.
        let outcome = run_turn(
            &store,
            &mut log,
            &provider,
            &ToolRegistry::default(),
            &TurnConfig::default(),
            &CancellationToken::new(),
            &mut no_steers(),
            1,
            &|_| {},
            Some(&hooks),
        )
        .await
        .unwrap();
        assert_eq!(outcome, TurnOutcome::Completed);
        assert_eq!(provider.seen_contexts.lock().unwrap().len(), 2, "two steps");
        let texts = provider.seen_texts.lock().unwrap();
        assert!(
            texts[1].contains("keep going"),
            "model should see steer: {}",
            texts[1]
        );
    }

    #[tokio::test]
    async fn turn_stopping_reports_max_tokens_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let mut log = store.create(None).unwrap();
        log.append(&SessionEvent::UserMessage(UserMessage {
            intent: UserIntent::Followup,
            content: vec![ContentPart::Text {
                text: "write it all".into(),
            }],
            source: None,
        }))
        .unwrap();
        // The truncated tool call was dropped by the provider: an empty
        // MaxTokens message, then a normal answer after the hook's steer.
        let provider = Scripted::new(vec![
            StepOutcome::Committed(assistant("", StopReason::MaxTokens, vec![])),
            StepOutcome::Committed(assistant("split", StopReason::EndTurn, vec![])),
        ]);
        let hooks = ScriptedLoop::new();
        hooks
            .turn_stopping
            .lock()
            .unwrap()
            .push(TurnStoppingAction::Stop);
        hooks
            .turn_stopping
            .lock()
            .unwrap()
            .push(TurnStoppingAction::Continue {
                messages: vec!["output was cut; split it".into()],
            });
        let outcome = run_turn(
            &store,
            &mut log,
            &provider,
            &ToolRegistry::default(),
            &TurnConfig::default(),
            &CancellationToken::new(),
            &mut no_steers(),
            1,
            &|_| {},
            Some(&hooks),
        )
        .await
        .unwrap();
        assert_eq!(outcome, TurnOutcome::Completed);
        let entries = hooks.log.lock().unwrap();
        let stops: Vec<_> = entries
            .iter()
            .filter(|e| e.starts_with("turn_stopping"))
            .cloned()
            .collect();
        assert_eq!(
            stops,
            vec!["turn_stopping:1:1:MaxTokens", "turn_stopping:1:2:EndTurn"]
        );
        let texts = provider.seen_texts.lock().unwrap();
        assert!(
            texts[1].contains("output was cut"),
            "model sees the steer: {}",
            texts[1]
        );
    }

    #[tokio::test]
    async fn request_error_retry_overrides_non_retryable() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let mut log = store.create(None).unwrap();
        log.append(&SessionEvent::UserMessage(UserMessage {
            intent: UserIntent::Followup,
            content: vec![ContentPart::Text { text: "hi".into() }],
            source: None,
        }))
        .unwrap();
        let provider = Scripted::new(vec![
            StepOutcome::Failed {
                error: ProviderError {
                    code: "RATE_LIMIT",
                    retryable: false,
                    message: "too fast".into(),
                    retry_after: None,
                },
                partial: vec![],
            },
            StepOutcome::Committed(assistant("recovered", StopReason::EndTurn, vec![])),
        ]);
        let hooks = ScriptedLoop::new();
        hooks
            .request_error
            .lock()
            .unwrap()
            .push(RequestErrorAction::Retry);
        let outcome = run_turn(
            &store,
            &mut log,
            &provider,
            &ToolRegistry::default(),
            &TurnConfig {
                max_retries: 0,
                ..Default::default()
            },
            &CancellationToken::new(),
            &mut no_steers(),
            1,
            &|_| {},
            Some(&hooks),
        )
        .await
        .unwrap();
        assert_eq!(outcome, TurnOutcome::Completed);
        let log_entries = hooks.log.lock().unwrap();
        assert!(log_entries.contains(&"request_error:1:1:RATE_LIMIT".to_string()));
    }

    #[tokio::test]
    async fn request_hook_observes_every_step() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let mut log = store.create(None).unwrap();
        log.append(&SessionEvent::UserMessage(UserMessage {
            intent: UserIntent::Followup,
            content: vec![ContentPart::Text { text: "hi".into() }],
            source: None,
        }))
        .unwrap();
        let tools = ToolRegistry::default();
        tools.register(Arc::new(Echo));
        let provider = Scripted::new(vec![
            StepOutcome::Committed(assistant("call", StopReason::ToolUse, vec![("c1", "Echo")])),
            StepOutcome::Committed(assistant("done", StopReason::EndTurn, vec![])),
        ]);
        let hooks = ScriptedLoop::new();
        let outcome = run_turn(
            &store,
            &mut log,
            &provider,
            &tools,
            &TurnConfig::default(),
            &CancellationToken::new(),
            &mut no_steers(),
            1,
            &|_| {},
            Some(&hooks),
        )
        .await
        .unwrap();
        assert_eq!(outcome, TurnOutcome::Completed);
        let log_entries = hooks.log.lock().unwrap();
        assert_eq!(
            log_entries
                .iter()
                .filter(|l| l.starts_with("request:"))
                .count(),
            2
        );
        assert_eq!(
            log_entries
                .iter()
                .filter(|l| l.starts_with("pre_step:"))
                .count(),
            2
        );
    }
}
