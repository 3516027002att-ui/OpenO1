use super::*;
use crate::{
    BudgetSlice, EffectiveBudget, IndependentBranchSpec, IntakeTriage, OrchestrationProfile,
    SpawnPolicy, ToolAccessScope, WorkPacket, WorkerArchetype, swarm::Member,
};
use openo1_protocol::{OrchestrationProfileKind, SwarmBoard, SwarmPost, SwarmState};
use std::sync::atomic::Ordering;
use tokio::time::{Duration, timeout};

fn task() -> SharedState {
    let profile = OrchestrationProfile::for_kind(OrchestrationProfileKind::Swarm);
    let goal = IntakeTriage::triage("Compare the two sources", &profile).goal;
    SharedState::new("review", goal, profile, EffectiveBudget::default(), "base")
}

fn plan() -> ProblemMap {
    ProblemMap {
        independent_branches: ["alpha", "beta"]
            .map(|name| IndependentBranchSpec {
                branch_id: name.into(),
                title: name.into(),
                objective: format!("read {name}"),
                archetype: WorkerArchetype::Investigator,
                target_paths: vec![],
                depends_on: vec![],
            })
            .into(),
        objectives: vec![],
        unknowns: vec![],
        hypotheses: vec![],
        evidence_needs: vec![],
        dependencies: vec![],
        verification_needs: vec![],
        risks: vec![],
        single_branch_justification: None,
    }
}

fn worker(team: &Arc<Runtime>, name: &str) -> Arc<Member> {
    let archetype = WorkerArchetype::Investigator;
    let packet = WorkPacket {
        packet_id: name.into(),
        run_id: "review".into(),
        route_id: "route".into(),
        node_id: format!("r0_{name}"),
        archetype,
        objective: format!("read {name}"),
        constraints: vec![],
        tool_scope: ToolAccessScope::tier0_read_only(),
        budget_slice: BudgetSlice {
            max_tokens: 3000,
            max_tool_calls: 10,
            max_steps: 5,
        },
        spawn_policy: SpawnPolicy::SpawnFreshWorker { archetype },
        context_brief: String::new(),
        required_receipts: false,
    };
    Member::bind(team, &packet, "local")
}

async fn open(s: &mut SharedState, slots: usize) -> Arc<Runtime> {
    Runtime::open(
        s,
        None,
        ConcurrencyGate::new(slots),
        CancellationToken::new(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn broadcast_survives_replay_and_needs_one_response_from_each_recipient() {
    let mut state = task();
    let runtime = open(&mut state, 1).await;
    runtime.enqueue(None, Some("memo".into()), "private".into());
    runtime.plan(&plan()).await.unwrap();
    let memo = vec![Some("memo".to_owned())];
    assert_eq!(
        runtime
            .take_mail("alpha")
            .into_iter()
            .map(|v| v.0)
            .collect::<Vec<_>>(),
        memo
    );
    runtime.acknowledge("alpha", vec!["memo".into(), "memo".into()]);
    assert!(runtime.snapshot(&mut state).unwrap().is_empty());
    let mut saved: SharedState =
        serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
    let recovered = open(&mut saved, 1).await;
    recovered.plan(&plan()).await.unwrap();
    recovered.enqueue(None, Some("memo".into()), "private".into());
    recovered.enqueue(Some("beta"), Some("only".into()), "beta only".into());
    assert!(recovered.take_mail("alpha").is_empty());
    assert!(recovered.take_mail(VERIFIER).is_empty());
    assert_eq!(recovered.take_mail("beta").len(), 2);
    recovered.acknowledge("alpha", vec!["only".into()]);
    assert!(recovered.snapshot(&mut saved).unwrap().is_empty());
    recovered.acknowledge("beta", vec!["memo".into(), "only".into()]);
    assert_eq!(recovered.snapshot(&mut saved).unwrap(), ["memo", "only"]);
    assert!(recovered.snapshot(&mut saved).unwrap().is_empty());
}

#[tokio::test]
async fn rejected_local_resume_preserves_the_last_good_snapshot() {
    let mut state = task();
    let team = open(&mut state, 1).await;
    team.plan(&plan()).await.unwrap();
    team.snapshot(&mut state).unwrap();
    let saved = state.swarm.clone();
    state.run_id = "other".into();
    let rejected = Runtime::open(
        &mut state,
        None,
        ConcurrencyGate::new(1),
        CancellationToken::new(),
    )
    .await;
    assert!(rejected.is_err());
    assert!(state.swarm == saved);
    state.run_id = "review".into();
    let restored = open(&mut state, 1).await;
    assert_eq!(restored.board.lock().await.posts().len(), 2);
}

#[tokio::test]
async fn a_published_delivery_cannot_be_reopened_or_dispatched_again() {
    let mut state = task();
    let team = open(&mut state, 2).await;
    team.plan(&plan()).await.unwrap();
    team.finish(None, "verified result").await.unwrap();
    team.snapshot(&mut state).unwrap();
    let saved = state.swarm.clone();
    let result = Runtime::open(
        &mut state,
        None,
        ConcurrencyGate::new(2),
        CancellationToken::new(),
    )
    .await;
    assert!(result.is_err());
    assert_eq!(saved, state.swarm);
}

struct RejectAppend;

#[async_trait::async_trait]
impl SwarmStore for RejectAppend {
    async fn load(&self, _: &str) -> Result<Option<SwarmBoard>, String> {
        Ok(None)
    }
    async fn publish(&self, state: &SwarmState, _: &[SwarmPost]) -> Result<(), String> {
        if state.revision == 1 {
            Ok(())
        } else {
            Err("disk full".into())
        }
    }
}

#[tokio::test]
async fn rejected_publication_never_advances_the_board_or_notifies_readers() {
    let mut state = task();
    let cancel = CancellationToken::new();
    let runtime = Runtime::open(
        &mut state,
        Some(Arc::new(RejectAppend)),
        ConcurrencyGate::new(1),
        cancel.clone(),
    )
    .await
    .unwrap();
    let changed = runtime.changed.subscribe();
    assert!(runtime.plan(&plan()).await.is_err());
    assert!(cancel.is_cancelled());
    assert!(!changed.has_changed().unwrap());
    let board = runtime.board.lock().await;
    assert!(board.posts().is_empty());
    assert_eq!(board.state().revision, 1);
    assert_eq!(board.state().members.len(), 2);
    board.validate().unwrap();
}

#[tokio::test]
async fn a_batch_of_parked_members_elects_a_single_worker_to_continue() {
    timeout(Duration::from_secs(3), async {
        let mut state = task();
        let team = open(&mut state, 2).await;
        team.plan(&plan()).await.unwrap();
        let alpha = worker(&team, "alpha");
        let beta = worker(&team, "beta");
        let (_sender, mut a) = watch::channel(false);
        let mut b = a.clone();
        let cancel = CancellationToken::new();
        for member in [&alpha, &beta] {
            member.before(&mut a, &cancel, true).await.unwrap();
            member.responded().await;
            member.wait_requested.store(true, Ordering::Release);
        }
        let second = beta.before(&mut b, &cancel, false);
        tokio::pin!(second);
        tokio::select! {
            biased;
            _ = &mut second => panic!("both workers left the waiting group"),
            result = alpha.before(&mut a, &cancel, false) => { result.unwrap(); }
        }
        assert_eq!(team.gate.in_flight(), 1);
        assert_eq!(
            team.board.lock().await.member("beta").unwrap().status,
            Status::Waiting
        );
        alpha.end(true, false).await;
        second.await.unwrap();
        beta.end(true, false).await;
        assert_eq!(team.gate.in_flight(), 0);
    })
    .await
    .expect("workers kept waiting for each other");
}

#[tokio::test]
async fn waiting_releases_the_only_slot_and_cancelled_or_paused_workers_cannot_keep_it() {
    timeout(Duration::from_secs(3), async {
        let mut state = task();
        let team = open(&mut state, 1).await;
        team.plan(&plan()).await.unwrap();
        team.write(|b, _| {
            b.member_mut("beta")?.worker_id = Some("beta".to_owned());
            Ok(())
        })
        .await
        .unwrap();
        let a = worker(&team, "alpha");
        let b = worker(&team, "beta");
        let (pause_a, mut p_a) = watch::channel(false);
        let (_pause_b, mut p_b) = watch::channel(false);
        let cancel = CancellationToken::new();
        a.before(&mut p_a, &cancel, true).await.unwrap();
        a.responded().await;
        assert_eq!(team.gate.in_flight(), 1);
        a.wait_requested.store(true, Ordering::Release);
        let wait = a.before(&mut p_a, &cancel, false);
        tokio::pin!(wait);
        tokio::select! {
            biased;
            _ = &mut wait => panic!("missing wait"),
            acquired = b.before(&mut p_b,&cancel,true) => {acquired.unwrap();}
        }
        assert_eq!(
            team.board.lock().await.member("alpha").unwrap().status,
            Status::Waiting
        );
        b.responded().await;
        team.write(|board, now| {
            board.post_exact(
                "beta",
                Kind::Message,
                "answer".into(),
                &["alpha".into()],
                None,
                now,
            )?;
            Ok(())
        })
        .await
        .unwrap();
        pause_a.send(true).unwrap();
        let mut changes = team.changed.subscribe();
        tokio::select! {
            biased;
            _ = &mut wait => panic!("pause bypassed"),
            _ = changes.changed() => {}
        }
        assert_eq!(
            team.board.lock().await.member("alpha").unwrap().status,
            Status::Paused
        );
        b.end(true, false).await;
        assert_eq!(team.gate.in_flight(), 0);
        pause_a.send(false).unwrap();
        assert!(
            serde_json::to_string(&wait.await.unwrap())
                .unwrap()
                .contains("answer")
        );
        assert_eq!(team.gate.in_flight(), 1);
        cancel.cancel();
        let (_p, mut rx) = watch::channel(false);
        assert!(a.before(&mut rx, &cancel, false).await.is_err());
        assert_eq!(team.gate.in_flight(), 0);
    })
    .await
    .expect("single-slot wait stalled");
}
