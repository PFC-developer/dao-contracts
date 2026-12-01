use super::*;

type Fixture = (
    OwnedDeps<MockStorage, MockApi, MockQuerier>,
    Env,
    Rc<RefCell<Host>>,
);

fn push(host: &Rc<RefCell<Host>>, start_height: u64, status: Status) -> u64 {
    let mut host = host.borrow_mut();
    let id = host.proposals.len() as u64 + 1;
    host.proposals.push(ProposalRecord {
        id,
        proposal: snapshot(start_height, status),
    });
    id
}

fn set_status(host: &Rc<RefCell<Host>>, id: u64, status: Status) {
    host.borrow_mut().proposals[id as usize - 1].proposal.status = status;
}

fn set_msgs(host: &Rc<RefCell<Host>>, id: u64, msgs: &[CosmosMsg]) {
    host.borrow_mut().messages.insert(id, msgs.to_vec());
}

fn msgs_of(host: &Rc<RefCell<Host>>, id: u64) -> Vec<CosmosMsg> {
    proposal_msgs(&host.borrow(), id)
}

// Every blocked proposal ID, whichever messages it is filed under.
fn gated(deps: &OwnedDeps<MockStorage, MockApi, MockQuerier>) -> Vec<u64> {
    let mut ids: Vec<u64> = GATED
        .range(&deps.storage, None, None, Order::Ascending)
        .map(|entry| entry.unwrap().0 .1)
        .filter(|&id| {
            id <= BOUNDARY
                .may_load(&deps.storage)
                .unwrap()
                .map_or(0, |b| b.proposal_count)
        })
        .collect();
    ids.sort_unstable();
    ids
}

fn cursor(deps: &OwnedDeps<MockStorage, MockApi, MockQuerier>) -> u64 {
    BOUNDARY.load(&deps.storage).unwrap().proposal_count
}

fn attribute<'a>(response: &'a Response, key: &str) -> Option<&'a str> {
    response
        .attributes
        .iter()
        .find(|attr| attr.key == key)
        .map(|attr| attr.value.as_str())
}

// Adopt with the given proposals already created after the reviewed one.
fn adopted(after_review: &[Status]) -> (Fixture, Response) {
    let (mut deps, env, host, payload) = fixture();
    for status in after_review {
        push(&host, env.block.height - 1, *status);
    }
    let response = migrate(deps.as_mut(), env.clone(), payload).unwrap();
    ((deps, env, host), response)
}

#[test]
fn hook_is_untouched_before_adoption() {
    let (mut deps, env, _, _) = fixture();
    let msgs = fixture_msg("early");
    let response = hook(deps.as_mut(), &env, &msgs).unwrap();
    assert_eq!(response, Response::new().add_messages(msgs));
    assert!(gated(&deps).is_empty());
}

#[test]
fn adopted_core_accepts_hooks_only_from_the_pinned_module() {
    let ((mut deps, mut env, _), _) = adopted(&[]);
    env.block.height += 1;
    let other = Addr::unchecked("fixture-other-module");
    PROPOSAL_MODULES
        .save(
            &mut deps.storage,
            other.clone(),
            &ProposalModule {
                address: other.clone(),
                prefix: "B".to_owned(),
                status: ProposalModuleStatus::Enabled,
            },
        )
        .unwrap();
    let response = contract::execute(
        deps.as_mut(),
        env,
        cosmwasm_std::testing::mock_info(other.as_str(), &[]),
        dao_interface::msg::ExecuteMsg::ExecuteProposalHook {
            msgs: fixture_msg("other module"),
        },
    );
    assert!(response
        .unwrap_err()
        .to_string()
        .contains("unexpected proposal hook sender"));
}

#[test]
fn proposal_created_after_review_is_gated_instead_of_blocking_adoption() {
    let ((mut deps, mut env, host), response) = adopted(&[Status::Open]);
    assert_eq!(attribute(&response, "gated_proposals"), Some("2"));
    assert_eq!(gated(&deps), vec![2]);
    assert_eq!(cursor(&deps), 2);

    // A later proposal executes while the gated one is open, and after it passes.
    env.block.height += 1;
    let later = fixture_msg("later");
    let id = push(&host, env.block.height, Status::Executed);
    set_msgs(&host, id, &later);
    assert!(hook(deps.as_mut(), &env, &later).is_ok());
    set_status(&host, 2, Status::Passed);
    assert!(hook(deps.as_mut(), &env, &later).is_ok());
    assert_eq!(gated(&deps), vec![2]);

    // The gated proposal's own execution is refused.
    let stale = msgs_of(&host, 2);
    set_status(&host, 2, Status::Executed);
    assert!(hook(deps.as_mut(), &env, &stale)
        .unwrap_err()
        .to_string()
        .contains("proposal 2 predates the membership"));
    assert_eq!(gated(&deps), vec![2]);

    // The module records the failure. A new proposal carrying the same
    // messages executes and drops the entry.
    set_status(&host, 2, Status::ExecutionFailed);
    assert!(hook(deps.as_mut(), &env, &stale).is_ok());
    assert!(gated(&deps).is_empty());
    assert!(hook(deps.as_mut(), &env, &stale).is_ok());
    assert!(hook(deps.as_mut(), &env, &later).is_ok());
}

#[test]
fn adoption_without_unresolved_proposals_reports_none() {
    let ((deps, _, _), response) = adopted(&[Status::Executed, Status::Rejected]);
    assert_eq!(attribute(&response, "gated_proposals"), None);
    assert!(gated(&deps).is_empty());
    assert_eq!(cursor(&deps), 3);
}

#[test]
fn from_compatible_gates_unresolved_proposals_from_the_stock_interval() {
    let ((mut deps, mut env, host), _) = adopted(&[Status::Open]);
    settle_adoption(&host);
    set_contract_version(&mut deps.storage, contract::CONTRACT_NAME, "2.7.1").unwrap();
    env.block.height += 10;
    push(&host, env.block.height - 1, Status::Executed);
    let stale = push(&host, env.block.height - 1, Status::Passed);

    let response = migrate(deps.as_mut(), env.clone(), MigrateMsg::FromCompatible {}).unwrap();
    assert_eq!(attribute(&response, "gated_proposals"), Some("4"));
    assert_eq!(gated(&deps), vec![2, stale]);
    assert_eq!(cursor(&deps), stale);

    let same_block = push(&host, env.block.height, Status::Open);
    env.block.height += 1;
    let fresh = push(&host, env.block.height, Status::Executed);
    assert!(hook(deps.as_mut(), &env, &msgs_of(&host, fresh)).is_ok());
    assert_eq!(gated(&deps), vec![2, stale, same_block]);

    set_status(&host, stale, Status::Executed);
    let error = hook(deps.as_mut(), &env, &msgs_of(&host, stale))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("proposal 4 predates the membership"),
        "{error}"
    );
}

#[test]
fn from_compatible_retires_proposals_already_executed_under_stock_code() {
    let ((mut deps, mut env, host), _) = adopted(&[Status::Passed, Status::Open]);
    settle_adoption(&host);
    set_contract_version(&mut deps.storage, contract::CONTRACT_NAME, "2.7.1").unwrap();
    env.block.height += 10;
    set_status(&host, 2, Status::Executed);

    let response = migrate(deps.as_mut(), env.clone(), MigrateMsg::FromCompatible {}).unwrap();
    assert_eq!(attribute(&response, "pruned"), Some("1"));
    assert_eq!(gated(&deps), vec![3]);

    env.block.height += 1;
    let repeated = msgs_of(&host, 2);
    let fresh = push(&host, env.block.height, Status::Executed);
    set_msgs(&host, fresh, &repeated);
    assert!(hook(deps.as_mut(), &env, &repeated).is_ok());
}

#[test]
fn compatible_migration_pruning_resumes_from_the_saved_cursor() {
    let batch = PROPOSALS_PER_CHECKPOINT as usize;
    let ((mut deps, mut env, host), _) = adopted(&vec![Status::Passed; batch + 1]);
    settle_adoption(&host);
    for id in 2..=batch as u64 + 2 {
        set_status(&host, id, Status::Executed);
    }

    env.block.height += 1;
    let first = migrate(deps.as_mut(), env.clone(), MigrateMsg::FromCompatible {}).unwrap();
    assert_eq!(attribute(&first, "prune_complete"), Some("false"));
    assert_eq!(gated(&deps), vec![batch as u64 + 2]);

    env.block.height += 1;
    let second = migrate(deps.as_mut(), env, MigrateMsg::FromCompatible {}).unwrap();
    assert_eq!(attribute(&second, "pruned"), Some("1"));
    assert_eq!(attribute(&second, "prune_complete"), Some("true"));
    assert!(gated(&deps).is_empty());
}

#[test]
fn ordinary_executions_retire_rows_left_by_stock_code_without_another_migration() {
    // More gated proposals ran under stock code than one migration retires.
    // The default build has no checkpoint, so ordinary executions must clear
    // the rest; another migration would also block every open proposal.
    let batch = PROPOSALS_PER_CHECKPOINT as usize;
    let ((mut deps, mut env, host), _) = adopted(&vec![Status::Passed; batch + 1]);
    settle_adoption(&host);
    for id in 2..=batch as u64 + 2 {
        set_status(&host, id, Status::Executed);
    }
    env.block.height += 1;
    let response = migrate(deps.as_mut(), env.clone(), MigrateMsg::FromCompatible {}).unwrap();
    assert_eq!(attribute(&response, "prune_complete"), Some("false"));
    let left = batch as u64 + 2;
    assert_eq!(gated(&deps), vec![left]);

    env.block.height += 1;
    let repeated = msgs_of(&host, left);
    // Until it is retired, the leftover row refuses its own payload.
    assert!(hook(deps.as_mut(), &env, &repeated).is_err());
    assert!(hook(deps.as_mut(), &env, &fixture_msg("unrelated")).is_ok());
    assert!(gated(&deps).is_empty());
    let fresh = push(&host, env.block.height, Status::Executed);
    set_msgs(&host, fresh, &repeated);
    env.block.height += 1;
    assert!(hook(deps.as_mut(), &env, &repeated).is_ok());
}

#[test]
fn settled_gated_proposals_are_dropped_by_a_proposal_with_the_same_messages() {
    for status in [
        Status::Rejected,
        Status::Closed,
        Status::ExecutionFailed,
        Status::Vetoed,
    ] {
        let ((mut deps, mut env, host), _) = adopted(&[
            Status::Open,
            Status::VetoTimelock {
                expiration: cw_utils::Expiration::Never {},
            },
        ]);
        assert_eq!(gated(&deps), vec![2, 3]);
        env.block.height += 1;
        set_status(&host, 2, status);
        assert!(hook(deps.as_mut(), &env, &msgs_of(&host, 2)).is_ok());
        assert_eq!(gated(&deps), vec![3]);
    }
}

#[test]
fn every_execution_retires_a_few_settled_entries_but_never_the_running_one() {
    let after_review = vec![Status::Open; 3 * ROWS_PRUNED_PER_EXECUTION];
    let ((mut deps, mut env, host), _) = adopted(&after_review);
    let rows = after_review.len() as u64;
    env.block.height += 1;
    let later = fixture_msg("later");

    // Nothing has settled, so nothing is retired.
    assert!(hook(deps.as_mut(), &env, &later).is_ok());
    assert_eq!(gated(&deps).len() as u64, rows);

    // A blocked proposal the module reports as executed, running with its own
    // messages, is refused rather than retired: it may be the one whose
    // execution this hook is deciding.
    for id in 2..=rows + 1 {
        set_status(&host, id, Status::Executed);
    }
    assert!(hook(deps.as_mut(), &env, &msgs_of(&host, 2)).is_err());
    assert_eq!(gated(&deps).len() as u64, rows);

    // Rejected rows, and executed rows whose messages differ from the running
    // ones, go a batch at a time, and the walk wraps around.
    for id in 2..=rows / 2 + 1 {
        set_status(&host, id, Status::Rejected);
    }
    for remaining in [2, 1, 1, 0] {
        assert!(hook(deps.as_mut(), &env, &later).is_ok());
        assert_eq!(
            gated(&deps).len(),
            remaining * ROWS_PRUNED_PER_EXECUTION,
            "after an execution"
        );
    }
}

#[test]
fn settled_payload_is_usable_again_however_many_proposals_blocked_it() {
    let shared = fixture_msg("shared");
    let block = |rows: usize| {
        let (mut deps, env, host, payload) = fixture();
        for _ in 0..rows {
            let id = push(&host, env.block.height - 1, Status::Open);
            set_msgs(&host, id, &shared);
        }
        migrate(deps.as_mut(), env.clone(), payload).unwrap();
        let mut env = env;
        env.block.height += 1;
        (deps, env, host)
    };
    let settle = |host: &Rc<RefCell<Host>>, rows: usize| {
        for id in 2..rows as u64 + 2 {
            set_status(host, id, Status::Rejected);
        }
    };

    // Up to twice the limit, one execution drops the settled rows itself.
    let rows = MAX_PAYLOAD_ROWS_READ;
    let (mut deps, env, host) = block(rows);
    assert!(hook(deps.as_mut(), &env, &shared)
        .unwrap_err()
        .to_string()
        .contains("batch blocked by too many proposals"));
    settle(&host, rows);
    assert!(hook(deps.as_mut(), &env, &shared).is_ok());
    assert!(gated(&deps).is_empty());

    // Past that, other executions retire the settled rows until it fits.
    let rows = MAX_PAYLOAD_ROWS_READ + ROWS_PRUNED_PER_EXECUTION + 1;
    let (mut deps, env, host) = block(rows);
    settle(&host, rows);
    let later = fixture_msg("later");
    assert!(hook(deps.as_mut(), &env, &shared).is_err());
    assert!(hook(deps.as_mut(), &env, &later).is_ok());
    assert!(hook(deps.as_mut(), &env, &shared).is_err());
    assert!(hook(deps.as_mut(), &env, &later).is_ok());
    assert!(hook(deps.as_mut(), &env, &shared).is_ok());
    assert!(gated(&deps).is_empty());
}

#[cfg(not(feature = "phoenix-rotation"))]
#[test]
fn default_build_finishes_a_long_boundary_height_tail_itself() {
    let ((mut deps, mut env, host), _) = adopted(&[]);
    let tail = MAX_PROPOSALS_TO_CHECK + 100;
    for _ in 0..tail {
        push(&host, env.block.height, Status::Open);
    }
    env.block.height += 1;
    assert!(hook(deps.as_mut(), &env, &fixture_msg("later")).is_ok());
    assert_eq!(cursor(&deps), tail + 1);
    assert_eq!(gated(&deps).len() as u64, tail);
    set_status(&host, tail + 1, Status::Executed);
    assert!(hook(deps.as_mut(), &env, &msgs_of(&host, tail + 1)).is_err());
}

#[test]
fn proposal_without_messages_is_reported_but_never_filed() {
    // v2.4.0 marks a proposal with no messages executed without calling the core.
    let (mut deps, env, host, payload) = fixture();
    let empty = push(&host, env.block.height - 1, Status::Open);
    set_msgs(&host, empty, &[]);
    let response = migrate(deps.as_mut(), env.clone(), payload).unwrap();
    assert_eq!(attribute(&response, "gated_proposals"), Some("2"));
    assert!(gated(&deps).is_empty());
    let mut env = env;
    env.block.height += 1;
    set_status(&host, empty, Status::Executed);
    assert!(hook(deps.as_mut(), &env, &fixture_msg("later")).is_ok());
}

#[test]
fn proposal_payload_must_be_verified_before_a_boundary_can_commit() {
    let (mut deps, env, host, payload) = fixture();
    let id = push(&host, env.block.height - 1, Status::Open);
    host.borrow_mut().extra = Some(Box::new(move |query| match query {
        WasmQuery::Smart { contract_addr, msg }
            if contract_addr == PROPOSAL
                && from_json::<ProposalQuery>(msg).ok()
                    == Some(ProposalQuery::Proposal { proposal_id: id }) =>
        {
            Some(Binary::from(br#"{"id":2,"proposal":{}}"#.as_slice()))
        }
        _ => None,
    }));
    assert!(migrate(deps.as_mut(), env, payload).is_err());
    assert!(BOUNDARY.may_load(&deps.storage).unwrap().is_none());
}

#[test]
fn executed_entry_with_other_messages_is_dropped_instead_of_refused() {
    // A key collision, or a proposal settled outside this core, must not
    // refuse a different proposal for good.
    let ((mut deps, mut env, host), _) = adopted(&[Status::Open]);
    env.block.height += 1;
    let filed = msgs_of(&host, 2);
    set_msgs(&host, 2, &fixture_msg("other"));
    set_status(&host, 2, Status::Executed);
    assert!(hook(deps.as_mut(), &env, &filed).is_ok());
    assert!(gated(&deps).is_empty());
}

#[test]
fn boundary_height_proposals_do_not_block_later_proposals() {
    let ((mut deps, mut env, host), _) = adopted(&[]);
    let adoption_height = env.block.height;
    let open = push(&host, adoption_height, Status::Open);
    let empty = push(&host, adoption_height, Status::Executed);
    set_msgs(&host, empty, &[]);
    let dead = push(&host, adoption_height, Status::Rejected);
    env.block.height += 1;
    let later = fixture_msg("later");
    let running = push(&host, env.block.height, Status::Executed);
    set_msgs(&host, running, &later);

    assert!(hook(deps.as_mut(), &env, &later).is_ok());
    assert_eq!(gated(&deps), vec![open]);
    assert_eq!(cursor(&deps), dead);

    let stale = msgs_of(&host, open);
    set_status(&host, open, Status::Executed);
    assert!(hook(deps.as_mut(), &env, &stale)
        .unwrap_err()
        .to_string()
        .contains(&format!("proposal {open} predates")));
    assert!(hook(deps.as_mut(), &env, &later).is_ok());
    set_status(&host, open, Status::ExecutionFailed);
    assert!(hook(deps.as_mut(), &env, &stale).is_ok());
    assert!(gated(&deps).is_empty());
}

#[test]
fn boundary_height_proposal_is_refused_while_it_executes() {
    let ((mut deps, mut env, host), _) = adopted(&[]);
    let stale = fixture_msg("stale");
    let id = push(&host, env.block.height, Status::Executed);
    set_msgs(&host, id, &stale);
    env.block.height += 1;
    assert!(hook(deps.as_mut(), &env, &stale).is_err());
    // Nothing is recorded by a refused execution.
    assert_eq!(cursor(&deps), 1);
}

#[test]
fn boundary_height_scan_pages_through_every_proposal() {
    let ((mut deps, mut env, host), _) = adopted(&[]);
    for _ in 0..30 {
        push(&host, env.block.height, Status::Open);
    }
    env.block.height += 1;
    push(&host, env.block.height, Status::Open);
    assert!(hook(deps.as_mut(), &env, &fixture_msg("later")).is_ok());
    assert_eq!(gated(&deps), (2..=31).collect::<Vec<_>>());
    assert_eq!(cursor(&deps), 31);
    assert!(hook(deps.as_mut(), &env, &fixture_msg("later")).is_ok());
    assert_eq!(cursor(&deps), 31);
}

#[test]
fn unresolved_reviewed_proposal_still_fails() {
    let (mut deps, env, host, mut payload) = fixture();
    push(&host, env.block.height - 1, Status::Open);
    let MigrateMsg::AdoptPhoenix4856 {
        expected_proposal_count,
        ..
    } = &mut payload
    else {
        panic!("expected adoption fixture")
    };
    *expected_proposal_count = 2;
    assert!(migrate(deps.as_mut(), env, payload)
        .unwrap_err()
        .to_string()
        .contains("resolve legacy proposal 2"));
    assert!(BOUNDARY.may_load(&deps.storage).unwrap().is_none());
    assert!(gated(&deps).is_empty());
}

#[test]
fn any_number_of_unresolved_proposals_can_be_gated() {
    let (mut deps, env, host, payload) = fixture();
    let open = 5 * MAX_GATED_PER_PAYLOAD;
    for _ in 0..open {
        push(&host, env.block.height - 1, Status::Open);
    }
    migrate(deps.as_mut(), env.clone(), payload).unwrap();
    assert_eq!(gated(&deps).len(), open);

    // More created at the boundary height are filed by the next execution.
    let mut env = env;
    for _ in 0..open {
        push(&host, env.block.height, Status::Open);
    }
    env.block.height += 1;
    assert!(hook(deps.as_mut(), &env, &fixture_msg("later")).is_ok());
    assert_eq!(gated(&deps).len(), 2 * open);
    assert_eq!(cursor(&deps), 2 * open as u64 + 1);

    // Each one is still refused when it executes.
    let last = 2 * open as u64 + 1;
    set_status(&host, last, Status::Executed);
    assert!(hook(deps.as_mut(), &env, &msgs_of(&host, last)).is_err());
}

#[test]
fn only_executions_sharing_messages_with_too_many_blocked_proposals_fail() {
    let (mut deps, env, host, payload) = fixture();
    let shared = fixture_msg("shared");
    for _ in 0..=MAX_GATED_PER_PAYLOAD {
        let id = push(&host, env.block.height - 1, Status::Open);
        set_msgs(&host, id, &shared);
    }
    migrate(deps.as_mut(), env.clone(), payload).unwrap();
    assert_eq!(gated(&deps).len(), MAX_GATED_PER_PAYLOAD + 1);
    let mut env = env;
    env.block.height += 1;
    assert!(hook(deps.as_mut(), &env, &shared)
        .unwrap_err()
        .to_string()
        .contains("batch blocked by too many proposals"));
    assert!(hook(deps.as_mut(), &env, &fixture_msg("later")).is_ok());
}

#[cfg(not(feature = "phoenix-rotation"))]
#[test]
fn default_build_requests_no_reply() {
    use cosmwasm_std::{Reply, SubMsgResponse, SubMsgResult};
    let ((mut deps, mut env, _), _) = adopted(&[]);
    env.block.height += 1;
    let msgs = fixture_msg("later");
    let response = hook(deps.as_mut(), &env, &msgs).unwrap();
    assert_eq!(response, Response::new().add_messages(msgs));
    let reply = Reply {
        id: 4856,
        result: SubMsgResult::Ok(SubMsgResponse {
            events: vec![],
            data: None,
        }),
    };
    assert!(matches!(
        contract::reply(deps.as_mut(), env, reply),
        Err(ContractError::UnknownReplyID {})
    ));
}

// The group and proposal module as they stand once the adoption messages ran.
#[cfg(feature = "phoenix-rotation")]
fn settled(after_review: &[Status]) -> Fixture {
    let ((deps, env, host), _) = adopted(after_review);
    {
        let mut h = host.borrow_mut();
        h.core_admin = GOV.to_owned();
        h.members.remove(0);
        h.config.threshold = Threshold::AbsoluteCount {
            threshold: YES_WEIGHT,
        };
    }
    (deps, env, host)
}

#[cfg(feature = "phoenix-rotation")]
fn swap_member() -> Vec<MemberChange> {
    vec![
        MemberChange::Remove {
            address: roster::MEMBERS[1].to_owned(),
        },
        MemberChange::Add {
            address: "fixture-next".to_owned(),
            weight: 25,
        },
    ]
}

#[cfg(feature = "phoenix-rotation")]
#[test]
fn replacement_with_an_open_proposal_succeeds_and_gates_it() {
    let (mut deps, mut env, host) = settled(&[]);
    env.block.height += 1;
    let open = push(&host, env.block.height, Status::Open);
    env.block.height += 1;
    let response = sudo(
        deps.as_mut(),
        env.clone(),
        SudoMsg::ReplaceBoardMember {
            outgoing: roster::MEMBERS[1].to_owned(),
            incoming: "fixture-next".to_owned(),
            expected_weight: 25,
        },
    )
    .unwrap();
    assert_eq!(response.messages.len(), 1);
    assert_eq!(attribute(&response, "gated_proposals"), Some("2"));
    assert_eq!(gated(&deps), vec![open]);
    let boundary = BOUNDARY.load(&deps.storage).unwrap();
    assert_eq!(
        (boundary.height, boundary.proposal_count),
        (env.block.height, open)
    );

    // It can no longer execute, and proposals created afterwards can.
    let stale = msgs_of(&host, open);
    set_status(&host, open, Status::Executed);
    env.block.height += 1;
    assert!(hook(deps.as_mut(), &env, &stale).is_err());
    assert!(hook(deps.as_mut(), &env, &fixture_msg("later")).is_ok());
}

#[cfg(feature = "phoenix-rotation")]
#[test]
fn membership_update_gates_only_proposals_after_the_reviewed_count() {
    let (mut deps, mut env, host) = settled(&[Status::Open]);
    assert_eq!(gated(&deps), vec![2]);
    env.block.height += 1;
    let reviewed = push(&host, env.block.height, Status::Passed);
    let later = push(&host, env.block.height, Status::Open);
    env.block.height += 1;
    let update = |expected_proposal_count| SudoMsg::UpdateMembership {
        expected_members: host.borrow().members.clone(),
        expected_proposal_count,
        changes: swap_member(),
    };
    assert!(sudo(deps.as_mut(), env.clone(), update(later + 1))
        .unwrap_err()
        .to_string()
        .contains("proposal count below review"));
    assert!(sudo(deps.as_mut(), env.clone(), update(reviewed))
        .unwrap_err()
        .to_string()
        .contains(&format!("resolve legacy proposal {reviewed}")));
    assert_eq!(gated(&deps), vec![2]);

    // Earlier entries stay filed until an execution with their messages reads them.
    set_status(&host, 2, Status::Rejected);
    set_status(&host, reviewed, Status::Executed);
    let response = sudo(deps.as_mut(), env.clone(), update(reviewed)).unwrap();
    assert_eq!(attribute(&response, "gated_proposals"), Some("4"));
    assert_eq!(gated(&deps), vec![2, later]);
    assert_eq!(cursor(&deps), later);
}

#[cfg(feature = "phoenix-rotation")]
#[test]
fn execution_requests_a_reply_that_enforces_the_pinned_configuration() {
    use cosmwasm_std::ReplyOn;
    let (mut deps, mut env, host) = settled(&[]);
    env.block.height += 1;
    let msgs = [fixture_msg("first"), fixture_msg("last")].concat();
    let response = hook(deps.as_mut(), &env, &msgs).unwrap();
    let [first, last] = response.messages.as_slice() else {
        panic!("expected both messages")
    };
    assert_eq!((first.id, &first.reply_on), (0, &ReplyOn::Never));
    assert_eq!(
        (last.id, &last.reply_on),
        (GUARD_REPLY_ID, &ReplyOn::Success)
    );
    assert_eq!((&first.msg, &last.msg), (&msgs[0], &msgs[1]));
    assert!(hook(deps.as_mut(), &env, &[]).unwrap().messages.is_empty());

    let check = |deps: DepsMut| finish_guard(deps, &env).map_err(|err| err.to_string());
    assert_eq!(check(deps.as_mut()), Ok(Response::new()));
    assert!(GUARDED_BATCH.may_load(&deps.storage).unwrap().is_none());
    hook(deps.as_mut(), &env, &msgs).unwrap();

    let pinned = host.borrow().config.threshold.clone();
    host.borrow_mut().config.threshold = Threshold::AbsoluteCount {
        threshold: Uint128::new(50),
    };
    assert!(check(deps.as_mut())
        .unwrap_err()
        .contains("proposal threshold or DAO changed"));
    host.borrow_mut().config.threshold = pinned;

    let second = Addr::unchecked("fixture-second-module");
    PROPOSAL_MODULES
        .save(
            &mut deps.storage,
            second.clone(),
            &ProposalModule {
                address: second.clone(),
                prefix: "B".to_owned(),
                status: ProposalModuleStatus::Enabled,
            },
        )
        .unwrap();
    ACTIVE_PROPOSAL_MODULE_COUNT
        .save(&mut deps.storage, &2)
        .unwrap();
    assert!(check(deps.as_mut())
        .unwrap_err()
        .contains("unexpected proposal modules"));
    PROPOSAL_MODULES.remove(&mut deps.storage, second);
    ACTIVE_PROPOSAL_MODULE_COUNT
        .save(&mut deps.storage, &1)
        .unwrap();

    // The upgraded module keeps the same address and interface.
    host.borrow_mut().module_code = 999;

    host.borrow_mut().group_admin = GOV.to_owned();
    assert!(check(deps.as_mut())
        .unwrap_err()
        .contains("core must administer group membership"));
    host.borrow_mut().group_admin = CORE.to_owned();

    NOMINATED_ADMIN
        .save(&mut deps.storage, &Addr::unchecked("fixture-nominee"))
        .unwrap();
    assert!(check(deps.as_mut())
        .unwrap_err()
        .contains("core admin or nomination changed"));
    NOMINATED_ADMIN.remove(&mut deps.storage);

    ADMIN
        .save(&mut deps.storage, &Addr::unchecked("fixture-admin"))
        .unwrap();
    assert!(check(deps.as_mut())
        .unwrap_err()
        .contains("core admin or nomination changed"));
    ADMIN
        .save(&mut deps.storage, &Addr::unchecked(CORE))
        .unwrap();

    assert_eq!(check(deps.as_mut()), Ok(Response::new()));
}

#[cfg(feature = "phoenix-rotation")]
fn finish_guard(deps: DepsMut, env: &Env) -> Result<Response, ContractError> {
    use cosmwasm_std::{Reply, SubMsgResponse, SubMsgResult};
    let reply = Reply {
        id: GUARD_REPLY_ID,
        result: SubMsgResult::Ok(SubMsgResponse {
            events: vec![],
            data: None,
        }),
    };
    contract::reply(deps, env.clone(), reply)
}

#[cfg(feature = "phoenix-rotation")]
#[test]
fn ordinary_roster_updates_gate_proposals_from_the_previous_roster() {
    let (mut deps, mut env, host) = settled(&[]);
    env.block.height += 1;
    let open = push(&host, env.block.height, Status::Open);
    env.block.height += 1;
    let update = fixture_msg("membership change");
    hook(deps.as_mut(), &env, &update).unwrap();
    host.borrow_mut().members[0].addr = "fixture-next".to_owned();
    assert!(hook(deps.as_mut(), &env, &fixture_msg("nested proposal"))
        .unwrap_err()
        .to_string()
        .contains("nested execution after membership change"));
    let response = finish_guard(deps.as_mut(), &env).unwrap();
    assert_eq!(attribute(&response, "gated_proposals"), Some("2"));
    assert_eq!(gated(&deps), vec![open]);
    assert_eq!(
        BOUNDARY.load(&deps.storage).unwrap().height,
        env.block.height
    );
    assert!(hook(deps.as_mut(), &env, &fixture_msg("same block")).is_err());
    env.block.height += 1;
    assert!(hook(deps.as_mut(), &env, &fixture_msg("next block")).is_ok());
}

#[cfg(feature = "phoenix-rotation")]
#[test]
fn ordinary_proposals_preserve_an_installed_seat_and_its_voting_rules() {
    let (mut deps, mut env, host) = settled(&[]);
    let seat = "fixture-voting-proxy".to_owned();
    let member = Member {
        addr: seat.clone(),
        weight: SEAT_WEIGHT,
    };
    governance::SEAT
        .save(
            &mut deps.storage,
            &GovernanceSeat {
                address: seat,
                code_id: 77,
            },
        )
        .unwrap();
    host.borrow_mut().members.push(member.clone());
    env.block.height += 1;
    hook(deps.as_mut(), &env, &fixture_msg("ordinary")).unwrap();
    let original_period = host.borrow().config.max_voting_period;
    host.borrow_mut().members.pop();
    assert!(finish_guard(deps.as_mut(), &env)
        .unwrap_err()
        .to_string()
        .contains("seat membership is reserved"));
    host.borrow_mut().members.push(member);
    host.borrow_mut().config.allow_revoting = true;
    assert!(finish_guard(deps.as_mut(), &env)
        .unwrap_err()
        .to_string()
        .contains("voting settings changed"));
    host.borrow_mut().config.allow_revoting = false;
    host.borrow_mut().config.max_voting_period = Duration::Height(1);
    assert!(finish_guard(deps.as_mut(), &env)
        .unwrap_err()
        .to_string()
        .contains("voting settings changed"));
    host.borrow_mut().config.max_voting_period = original_period;

    push(&host, env.block.height, Status::Open);
    assert!(finish_guard(deps.as_mut(), &env)
        .unwrap_err()
        .to_string()
        .contains("voting settings differ"));
    host.borrow_mut()
        .proposals
        .last_mut()
        .unwrap()
        .proposal
        .expiration = original_period.after(&env.block);
    host.borrow_mut()
        .proposals
        .last_mut()
        .unwrap()
        .proposal
        .allow_revoting = true;
    assert!(finish_guard(deps.as_mut(), &env)
        .unwrap_err()
        .to_string()
        .contains("voting settings differ"));
    host.borrow_mut()
        .proposals
        .last_mut()
        .unwrap()
        .proposal
        .allow_revoting = false;
    assert_eq!(finish_guard(deps.as_mut(), &env).unwrap(), Response::new());
}

#[cfg(feature = "phoenix-rotation")]
#[test]
fn guard_checks_new_snapshots_against_protected_threshold_and_veto() {
    let (mut deps, mut env, host) = settled(&[]);
    env.block.height += 1;
    let veto = Some(VetoConfig {
        timelock_duration: Duration::Time(60),
        vetoer: GOV.to_owned(),
        early_execute: false,
        veto_before_passed: true,
    });
    host.borrow_mut().config.veto = veto.clone();
    hook(deps.as_mut(), &env, &fixture_msg("ordinary")).unwrap();
    let nested = hook(deps.as_mut(), &env, &fixture_msg("nested")).unwrap();
    assert_eq!(nested.messages[0].reply_on, cosmwasm_std::ReplyOn::Never);

    // A proposal created in the batch saves the configured voting period.
    let period = host.borrow().config.max_voting_period;
    let push_current = || {
        let id = push(&host, env.block.height, Status::Open);
        host.borrow_mut()
            .proposals
            .last_mut()
            .unwrap()
            .proposal
            .expiration = period.after(&env.block);
        id
    };
    for _ in 0..PROPOSALS_PER_QUERY {
        push_current();
        host.borrow_mut()
            .proposals
            .last_mut()
            .unwrap()
            .proposal
            .veto = veto.clone();
    }
    let id = push_current();
    let expected = format!("proposal {id} threshold or veto differs");
    assert!(finish_guard(deps.as_mut(), &env)
        .unwrap_err()
        .to_string()
        .contains(&expected));
    let mut h = host.borrow_mut();
    let proposal = &mut h.proposals.last_mut().unwrap().proposal;
    proposal.veto = veto.clone();
    proposal.threshold = Threshold::AbsoluteCount {
        threshold: Uint128::new(50),
    };
    drop(h);
    assert!(finish_guard(deps.as_mut(), &env)
        .unwrap_err()
        .to_string()
        .contains(&expected));
    let mut h = host.borrow_mut();
    h.proposals.last_mut().unwrap().proposal.threshold = Threshold::AbsoluteCount {
        threshold: YES_WEIGHT,
    };
    h.config.veto = None;
    drop(h);
    assert!(finish_guard(deps.as_mut(), &env)
        .unwrap_err()
        .to_string()
        .contains("proposal veto configuration changed"));
    host.borrow_mut().config.veto = veto;
    assert_eq!(finish_guard(deps.as_mut(), &env).unwrap(), Response::new());
}

#[cfg(feature = "phoenix-rotation")]
#[test]
fn guard_validates_roster_and_governance_can_repair_oversized_group() {
    let (mut deps, mut env, host) = settled(&[]);
    env.block.height += 1;
    hook(deps.as_mut(), &env, &fixture_msg("ordinary")).unwrap();
    host.borrow_mut().members[0].weight = 50;
    assert!(finish_guard(deps.as_mut(), &env)
        .unwrap_err()
        .to_string()
        .contains("need three directors"));
    let mut h = host.borrow_mut();
    h.members[0].weight = 25;
    let mut changes = vec![];
    for i in 0..4 {
        let address = format!("fixture-extra-{i}");
        h.members.push(Member {
            addr: address.clone(),
            weight: 0,
        });
        changes.push(MemberChange::Remove { address });
    }
    let expected_members = h.members.clone();
    drop(h);
    assert!(finish_guard(deps.as_mut(), &env)
        .unwrap_err()
        .to_string()
        .contains("too many group members"));
    // A rejected hook rolls all of its state back before a later sudo call.
    GUARDED_BATCH.remove(&mut deps.storage);
    let response = sudo(
        deps.as_mut(),
        env,
        SudoMsg::UpdateMembership {
            expected_members,
            expected_proposal_count: 1,
            changes,
        },
    )
    .unwrap();
    let CosmosMsg::Wasm(WasmMsg::Execute { msg, .. }) = &response.messages[0].msg else {
        panic!("expected a group update");
    };
    assert!(
        matches!(from_json(msg).unwrap(), GroupExecute::UpdateMembers { add, remove }
        if add.is_empty() && remove.len() == 4)
    );
}

#[cfg(feature = "phoenix-rotation")]
#[test]
fn checkpoint_handles_large_history_without_changing_execution_eligibility() {
    let (mut deps, mut env, host) = settled(&[]);
    env.block.height += 1;
    let open = push(&host, env.block.height, Status::Passed);
    let second = push(&host, env.block.height, Status::Open);
    for _ in 0..MAX_PROPOSALS_TO_CHECK {
        push(&host, env.block.height, Status::Closed);
    }
    let count = host.borrow().proposals.len();
    let update = |expected_proposal_count| SudoMsg::UpdateMembership {
        expected_members: host.borrow().members.clone(),
        expected_proposal_count,
        changes: swap_member(),
    };
    assert!(sudo(deps.as_mut(), env.clone(), update(1))
        .unwrap_err()
        .to_string()
        .contains("scan window exceeded"));
    let checkpoint =
        |deps: DepsMut| sudo(deps, env.clone(), SudoMsg::CheckpointProposalHistory {}).unwrap();
    let first = checkpoint(deps.as_mut());
    assert_eq!(attribute(&first, "checked_through"), Some("49"));
    assert_eq!(
        attribute(&first, "proposal_count"),
        Some(count.to_string().as_str())
    );
    for _ in 0..(count as u64 / PROPOSALS_PER_CHECKPOINT) {
        checkpoint(deps.as_mut());
    }
    assert_eq!(
        PENDING_HISTORY.load(&deps.storage).unwrap().through,
        count as u64
    );
    assert_eq!(cursor(&deps), 1);
    assert!(gated(&deps).is_empty());

    // A staged proposal can execute until a boundary makes it stale.
    let messages = msgs_of(&host, open);
    set_status(&host, open, Status::Executed);
    hook(deps.as_mut(), &env, &messages).unwrap();
    finish_guard(deps.as_mut(), &env).unwrap();
    assert!(sudo(deps.as_mut(), env.clone(), update(second))
        .unwrap_err()
        .to_string()
        .contains(&format!("resolve legacy proposal {second}")));
    let response = sudo(deps.as_mut(), env, update(open)).unwrap();
    assert_eq!(attribute(&response, "gated_proposals"), Some("3"));
    assert_eq!(cursor(&deps), count as u64);
    assert_eq!(gated(&deps), vec![second]);
    assert!(PENDING_HISTORY.may_load(&deps.storage).unwrap().is_none());
}

#[cfg(feature = "phoenix-rotation")]
#[test]
fn long_unresolved_checkpoint_history_activates_at_a_membership_boundary() {
    let (mut deps, mut env, host) = settled(&[]);
    env.block.height += 1;
    for _ in 0..MAX_PROPOSALS_TO_CHECK + 36 {
        push(&host, env.block.height, Status::Open);
    }
    let count = host.borrow().proposals.len() as u64;
    for _ in 0..count.div_ceil(PROPOSALS_PER_CHECKPOINT) {
        sudo(
            deps.as_mut(),
            env.clone(),
            SudoMsg::CheckpointProposalHistory {},
        )
        .unwrap();
    }
    assert!(gated(&deps).is_empty());
    sudo(
        deps.as_mut(),
        env.clone(),
        SudoMsg::UpdateMembership {
            expected_members: host.borrow().members.clone(),
            expected_proposal_count: 1,
            changes: swap_member(),
        },
    )
    .unwrap();
    assert_eq!(cursor(&deps), count);
    assert_eq!(gated(&deps).len() as u64, count - 1);
}

#[cfg(feature = "phoenix-rotation")]
#[test]
fn checkpoint_prunes_settled_entries_from_an_oversized_payload_bucket() {
    let shared = fixture_msg("shared");
    let (mut deps, mut env, host) = settled(&[]);
    for _ in 0..=MAX_GATED_PER_PAYLOAD {
        let id = push(&host, env.block.height, Status::Open);
        set_msgs(&host, id, &shared);
    }
    env.block.height += 1;
    sudo(
        deps.as_mut(),
        env.clone(),
        SudoMsg::CheckpointProposalHistory {},
    )
    .unwrap();
    sudo(
        deps.as_mut(),
        env.clone(),
        SudoMsg::CheckpointProposalHistory {},
    )
    .unwrap();
    assert!(hook(deps.as_mut(), &env, &shared).is_err());
    set_status(&host, 2, Status::Closed);
    for _ in 0..3 {
        sudo(
            deps.as_mut(),
            env.clone(),
            SudoMsg::CheckpointProposalHistory {},
        )
        .unwrap();
    }
    assert!(hook(deps.as_mut(), &env, &shared).is_ok());
}

#[cfg(feature = "phoenix-rotation")]
#[test]
fn checkpoint_advances_a_long_boundary_height_tail() {
    let (mut deps, mut env, host) = settled(&[]);
    for _ in 0..MAX_PROPOSALS_TO_CHECK + 1 {
        push(&host, env.block.height, Status::Open);
    }
    env.block.height += 1;
    sudo(
        deps.as_mut(),
        env.clone(),
        SudoMsg::CheckpointProposalHistory {},
    )
    .unwrap();
    assert_eq!(cursor(&deps), 1 + PROPOSALS_PER_CHECKPOINT);
    assert!(hook(deps.as_mut(), &env, &fixture_msg("later")).is_ok());
    assert_eq!(cursor(&deps), MAX_PROPOSALS_TO_CHECK + 2);
}

#[test]
fn adoption_requires_the_reviewed_group_hooks() {
    let (mut deps, env, host, mut payload) = fixture();
    host.borrow_mut().hooks = vec!["fixture-hook".to_owned()];
    assert!(migrate(deps.as_mut(), env.clone(), payload.clone())
        .unwrap_err()
        .to_string()
        .contains("group hooks differ from review"));
    let MigrateMsg::AdoptPhoenix4856 {
        expected_group_hooks,
        ..
    } = &mut payload
    else {
        panic!("expected adoption fixture")
    };
    *expected_group_hooks = vec!["fixture-hook".to_owned()];
    migrate(deps.as_mut(), env, payload.clone()).unwrap();

    // A message written before the field existed reviews an empty list.
    let json = String::from_utf8(to_json_vec(&payload).unwrap()).unwrap();
    let field = r#""expected_group_hooks":["fixture-hook"],"#;
    assert!(json.contains(field));
    let MigrateMsg::AdoptPhoenix4856 {
        expected_group_hooks,
        ..
    } = from_json(json.replace(field, "")).unwrap()
    else {
        panic!("expected adoption fixture")
    };
    assert!(expected_group_hooks.is_empty());
}

// The dispatch check refuses the messages that change these. The reply does
// not depend on having recognized the message that did it.
#[cfg(feature = "phoenix-rotation")]
#[test]
fn ordinary_proposal_cannot_change_proposal_module_hooks_or_pre_propose() {
    let changes: [fn(&mut Host); 3] = [
        |host| host.proposal_hooks.push("fixture-hook".to_owned()),
        |host| host.vote_hooks.push("fixture-hook".to_owned()),
        |host| {
            host.creation_policy = ProposalCreationPolicy::Module {
                addr: Addr::unchecked("fixture-pre-propose"),
            }
        },
    ];
    for change in changes {
        let (mut deps, mut env, host) = settled(&[]);
        env.block.height += 1;
        hook(deps.as_mut(), &env, &fixture_msg("module admin")).unwrap();
        change(&mut host.borrow_mut());
        assert!(finish_guard(deps.as_mut(), &env)
            .unwrap_err()
            .to_string()
            .contains("module hooks and pre-propose are reserved"));
    }

    // Hooks and a pre-propose module that governance installed stay in place.
    let (mut deps, mut env, host) = settled(&[]);
    host.borrow_mut().vote_hooks = vec!["fixture-hook".to_owned()];
    env.block.height += 1;
    hook(deps.as_mut(), &env, &fixture_msg("unrelated")).unwrap();
    finish_guard(deps.as_mut(), &env).unwrap();
}

#[cfg(feature = "phoenix-rotation")]
#[test]
fn ordinary_proposal_cannot_change_group_hooks() {
    let (mut deps, mut env, host) = settled(&[]);
    env.block.height += 1;
    hook(deps.as_mut(), &env, &fixture_msg("add hook")).unwrap();
    host.borrow_mut().hooks.push("fixture-hook".to_owned());
    assert!(finish_guard(deps.as_mut(), &env)
        .unwrap_err()
        .to_string()
        .contains("group hooks are reserved"));
    host.borrow_mut().hooks.clear();
    assert_eq!(finish_guard(deps.as_mut(), &env).unwrap(), Response::new());
}

// The reply wasmd delivers after the core instantiates a proposal module
// that returns callback messages.
#[cfg(feature = "phoenix-rotation")]
fn module_callback(deps: DepsMut, env: &Env, msgs: Vec<CosmosMsg>) -> Result<Response, String> {
    use cosmwasm_std::{Reply, SubMsgResponse, SubMsgResult};
    fn field(tag: u8, bytes: &[u8], out: &mut Vec<u8>) {
        out.push(tag);
        let mut len = bytes.len();
        while len >= 0x80 {
            out.push(len as u8 | 0x80);
            len >>= 7;
        }
        out.push(len as u8);
        out.extend_from_slice(bytes);
    }
    let callback =
        to_json_binary(&dao_interface::state::ModuleInstantiateCallback { msgs }).unwrap();
    let mut data = Vec::new();
    field(0x0a, b"fixture-new-module", &mut data);
    field(0x12, callback.as_slice(), &mut data);
    let reply = Reply {
        id: 0,
        result: SubMsgResult::Ok(SubMsgResponse {
            events: vec![],
            data: Some(data.into()),
        }),
    };
    contract::reply(deps, env.clone(), reply).map_err(|err| err.to_string())
}

#[cfg(feature = "phoenix-rotation")]
#[test]
fn new_module_callbacks_get_the_same_check_as_proposal_messages() {
    let (mut deps, mut env, _) = settled(&[]);
    env.block.height += 1;
    crate::state::TOTAL_PROPOSAL_MODULE_COUNT
        .save(&mut deps.storage, &1)
        .unwrap();
    let takeover: CosmosMsg = WasmMsg::UpdateAdmin {
        contract_addr: GROUP.to_owned(),
        admin: "fixture-attacker".to_owned(),
    }
    .into();

    // Outside a proposal the core is acting for governance or at instantiation.
    assert!(module_callback(deps.as_mut(), &env, vec![takeover.clone()]).is_ok());

    hook(deps.as_mut(), &env, &fixture_msg("add module")).unwrap();
    assert!(module_callback(deps.as_mut(), &env, vec![takeover])
        .unwrap_err()
        .contains("companion administration is reserved"));
    let harmless = fixture_msg("callback");
    let response = module_callback(deps.as_mut(), &env, harmless.clone()).unwrap();
    assert_eq!(response.messages[0].msg, harmless[0]);
}

#[cfg(feature = "phoenix-rotation")]
#[test]
fn governance_send_that_changes_the_roster_sets_a_boundary() {
    use cosmwasm_std::{Reply, ReplyOn, SubMsgResponse, SubMsgResult};
    let (mut deps, mut env, host) = settled(&[]);
    sudo(
        deps.as_mut(),
        env.clone(),
        SudoMsg::SetSendAsDao { enabled: true },
    )
    .unwrap();
    env.block.time = env.block.time.plus_seconds(48 * 60 * 60);
    env.block.height += 1;
    let open = push(&host, env.block.height, Status::Open);
    env.block.height += 1;
    let adoption = BOUNDARY.load(&deps.storage).unwrap();
    let send = SudoMsg::SendAsDao {
        messages: [fixture_msg("first"), fixture_msg("last")].concat(),
    };
    let finish = |deps: DepsMut| {
        let reply = Reply {
            id: SEND_REPLY_ID,
            result: SubMsgResult::Ok(SubMsgResponse {
                events: vec![],
                data: None,
            }),
        };
        contract::reply(deps, env.clone(), reply).unwrap()
    };

    // Messages that leave the roster alone leave proposals executable.
    let response = sudo(deps.as_mut(), env.clone(), send.clone()).unwrap();
    let [first, last] = response.messages.as_slice() else {
        panic!("expected both messages")
    };
    assert_eq!((first.id, &first.reply_on), (0, &ReplyOn::Never));
    assert_eq!(
        (last.id, &last.reply_on),
        (SEND_REPLY_ID, &ReplyOn::Success)
    );
    assert_eq!(finish(deps.as_mut()), Response::new());
    assert_eq!(BOUNDARY.load(&deps.storage).unwrap(), adoption);
    assert!(gated(&deps).is_empty());

    // A roster change blocks the proposals that snapshotted the old roster.
    sudo(deps.as_mut(), env.clone(), send).unwrap();
    host.borrow_mut().members[0].addr = "fixture-next".to_owned();
    let response = finish(deps.as_mut());
    assert_eq!(
        attribute(&response, "membership_boundary"),
        Some(env.block.height.to_string().as_str())
    );
    assert_eq!(attribute(&response, "gated_proposals"), Some("2"));
    assert_eq!(gated(&deps), vec![open]);
    let boundary = BOUNDARY.load(&deps.storage).unwrap();
    assert_eq!(
        (boundary.height, boundary.proposal_count),
        (env.block.height, open)
    );
}

#[cfg(feature = "phoenix-rotation")]
#[test]
fn governance_send_detects_weight_changes_on_later_roster_pages() {
    let (mut deps, mut env, host) = settled(&[]);
    env.block.height += 1;
    let open = push(&host, env.block.height, Status::Open);
    env.block.height += 1;
    host.borrow_mut().members = (0..32)
        .map(|i| Member {
            addr: format!("fixture-member-{i:02}"),
            weight: SEAT_WEIGHT,
        })
        .collect();
    governance::set_send_enabled(&mut deps.storage, env.block.time, true).unwrap();
    env.block.time = env.block.time.plus_seconds(48 * 60 * 60);
    governance::send_as_dao(
        deps.as_mut(),
        env.block.time,
        fixture_msg("governance send"),
    )
    .unwrap();
    host.borrow_mut().members[30].weight += 1;
    host.borrow_mut().members[31].weight -= 1;
    let response = governance::send_reply(deps.as_mut(), &env).unwrap();
    assert_eq!(attribute(&response, "gated_proposals"), Some("2"));
    assert_eq!(gated(&deps), vec![open]);
}

#[cfg(feature = "phoenix-rotation")]
#[test]
fn two_membership_actions_succeed_in_one_block() {
    let (mut deps, mut env, host) = settled(&[]);
    env.block.height += 1;
    let replace = |outgoing: &str, incoming: &str| SudoMsg::ReplaceBoardMember {
        outgoing: outgoing.to_owned(),
        incoming: incoming.to_owned(),
        expected_weight: SEAT_WEIGHT,
    };
    sudo(
        deps.as_mut(),
        env.clone(),
        replace(roster::MEMBERS[1], "fixture-next-1"),
    )
    .unwrap();
    {
        // The first update has applied. The block-start snapshot no longer
        // matches the roster the second action reads.
        let mut h = host.borrow_mut();
        h.members[0].addr = "fixture-next-1".to_owned();
        h.block_start_weight = Some(0);
    }
    sudo(
        deps.as_mut(),
        env.clone(),
        replace(roster::MEMBERS[2], "fixture-next-2"),
    )
    .unwrap();
    assert_eq!(
        BOUNDARY.load(&deps.storage).unwrap().height,
        env.block.height
    );
}

#[cfg(feature = "phoenix-rotation")]
fn checkpoint(deps: DepsMut, env: &Env) -> Response {
    sudo(deps, env.clone(), SudoMsg::CheckpointProposalHistory {}).unwrap()
}

#[cfg(feature = "phoenix-rotation")]
#[test]
fn staged_proposal_that_executes_leaves_no_entry_for_the_next_boundary() {
    let shared = fixture_msg("shared");
    let (mut deps, mut env, host) = settled(&[]);
    env.block.height += 1;
    // More proposals with the same messages than one proposal query page.
    let staged = PROPOSALS_PER_QUERY + 1;
    for _ in 0..staged {
        let id = push(&host, env.block.height, Status::Open);
        set_msgs(&host, id, &shared);
    }
    let last = staged + 1;
    env.block.height += 1;
    checkpoint(deps.as_mut(), &env);
    assert_eq!(PENDING_HISTORY.load(&deps.storage).unwrap().through, last);

    // The last one passes and executes under the roster it was created with.
    set_status(&host, last, Status::Executed);
    hook(deps.as_mut(), &env, &shared).unwrap();
    finish_guard(deps.as_mut(), &env).unwrap();

    sudo(
        deps.as_mut(),
        env.clone(),
        SudoMsg::UpdateMembership {
            expected_members: host.borrow().members.clone(),
            expected_proposal_count: 1,
            changes: swap_member(),
        },
    )
    .unwrap();
    assert_eq!(gated(&deps), (2..last).collect::<Vec<_>>());

    // A proposal created under the new roster with the same messages executes.
    env.block.height += 1;
    let fresh = push(&host, env.block.height, Status::Executed);
    set_msgs(&host, fresh, &shared);
    assert!(hook(deps.as_mut(), &env, &shared).is_ok());
}

#[cfg(feature = "phoenix-rotation")]
#[test]
fn execution_fails_while_too_many_staged_proposals_carry_its_messages() {
    let shared = fixture_msg("shared");
    let (mut deps, mut env, host) = settled(&[]);
    env.block.height += 1;
    for _ in 0..=MAX_GATED_PER_PAYLOAD {
        let id = push(&host, env.block.height, Status::Open);
        set_msgs(&host, id, &shared);
    }
    env.block.height += 1;
    checkpoint(deps.as_mut(), &env);
    checkpoint(deps.as_mut(), &env);
    assert!(hook(deps.as_mut(), &env, &shared)
        .unwrap_err()
        .to_string()
        .contains("batch staged by too many proposals"));
    assert!(hook(deps.as_mut(), &env, &fixture_msg("later")).is_ok());

    // One settles, and the pruning walk retires its row when it reaches it.
    set_status(&host, 2, Status::Rejected);
    let mut calls = 0;
    while attribute(&checkpoint(deps.as_mut(), &env), "pruned") == Some("0") {
        calls += 1;
        assert!(calls < 4, "pruning never reached the settled row");
    }
    assert!(hook(deps.as_mut(), &env, &shared).is_ok());
}

#[cfg(feature = "phoenix-rotation")]
#[test]
fn boundary_reports_only_staged_proposals_that_can_still_execute() {
    let (mut deps, mut env, host) = settled(&[]);
    env.block.height += 1;
    let staged = PROPOSALS_PER_QUERY + 2;
    for _ in 0..staged {
        push(&host, env.block.height, Status::Open);
    }
    env.block.height += 1;
    checkpoint(deps.as_mut(), &env);
    // Two of the staged proposals settle before membership changes.
    set_status(&host, 2, Status::Rejected);
    set_status(&host, 3, Status::Closed);
    let response = sudo(
        deps.as_mut(),
        env.clone(),
        SudoMsg::UpdateMembership {
            expected_members: host.borrow().members.clone(),
            expected_proposal_count: 1,
            changes: swap_member(),
        },
    )
    .unwrap();
    let expected: Vec<_> = (4..=PROPOSALS_PER_QUERY + 1)
        .map(|id| id.to_string())
        .collect();
    assert_eq!(
        attribute(&response, "gated_proposals"),
        Some(expected.join(",").as_str())
    );
    assert_eq!(
        attribute(&response, "gated_proposals_truncated"),
        Some("true")
    );

    // With every staged proposal listed, the report is not marked truncated.
    let (mut deps, mut env, host) = settled(&[]);
    env.block.height += 1;
    let open = push(&host, env.block.height, Status::Open);
    env.block.height += 1;
    checkpoint(deps.as_mut(), &env);
    let response = sudo(
        deps.as_mut(),
        env,
        SudoMsg::UpdateMembership {
            expected_members: host.borrow().members.clone(),
            expected_proposal_count: 1,
            changes: swap_member(),
        },
    )
    .unwrap();
    assert_eq!(
        attribute(&response, "gated_proposals"),
        Some(open.to_string().as_str())
    );
    assert_eq!(attribute(&response, "gated_proposals_truncated"), None);
}

#[cfg(feature = "phoenix-rotation")]
#[test]
fn checkpoint_reports_its_pruning_and_tail_progress() {
    let (mut deps, mut env, host) = settled(&[]);
    // Two proposals in the boundary block, then enough later ones that
    // pruning needs more than one call.
    push(&host, env.block.height, Status::Open);
    push(&host, env.block.height, Status::Open);
    env.block.height += 1;
    for _ in 0..PROPOSALS_PER_CHECKPOINT {
        push(&host, env.block.height, Status::Open);
    }
    env.block.height += 1;
    let first = checkpoint(deps.as_mut(), &env);
    assert_eq!(attribute(&first, "boundary_cursor"), Some("3"));
    assert_eq!(attribute(&first, "pruned"), Some("0"));
    assert_eq!(attribute(&first, "prune_complete"), Some("true"));
    assert_eq!(cursor(&deps), 3);
    checkpoint(deps.as_mut(), &env);

    // The walk resumes where the previous call stopped and then wraps, so the
    // events say when another call is still needed.
    for id in 2..=PROPOSALS_PER_CHECKPOINT + 3 {
        set_status(&host, id, Status::Rejected);
    }
    let full_batch = PROPOSALS_PER_CHECKPOINT.to_string();
    for (pruned, complete) in [("2", "true"), (full_batch.as_str(), "false"), ("0", "true")] {
        let response = checkpoint(deps.as_mut(), &env);
        assert_eq!(attribute(&response, "pruned"), Some(pruned));
        assert_eq!(attribute(&response, "prune_complete"), Some(complete));
    }
    assert!(gated(&deps).is_empty());
}

#[test]
fn adoption_requires_the_reviewed_proposal_module_hooks() {
    for vote in [false, true] {
        let (mut deps, env, host, mut payload) = fixture();
        let hook = vec!["fixture-hook".to_owned()];
        if vote {
            host.borrow_mut().vote_hooks = hook.clone();
        } else {
            host.borrow_mut().proposal_hooks = hook.clone();
        }
        let name = if vote { "vote" } else { "proposal" };
        assert!(migrate(deps.as_mut(), env.clone(), payload.clone())
            .unwrap_err()
            .to_string()
            .contains(&format!("{name} hooks differ from review")));
        let MigrateMsg::AdoptPhoenix4856 {
            expected_proposal_hooks,
            expected_vote_hooks,
            ..
        } = &mut payload
        else {
            panic!("expected adoption fixture")
        };
        *(if vote {
            expected_vote_hooks
        } else {
            expected_proposal_hooks
        }) = hook;
        migrate(deps.as_mut(), env, payload).unwrap();
    }
}

#[test]
fn opening_proposals_cannot_stop_adoption() {
    let (mut deps, env, host, payload) = fixture();
    let extra = 100;
    for _ in 0..MAX_PROPOSALS_TO_CHECK + extra {
        push(&host, env.block.height - 1, Status::Open);
    }
    let count = host.borrow().proposals.len() as u64;
    let response = migrate(deps.as_mut(), env.clone(), payload.clone()).unwrap();
    // One scan window is classified. The rest is left for later.
    assert_eq!(cursor(&deps), MAX_PROPOSALS_TO_CHECK);
    assert_eq!(
        attribute(&response, "unscanned_proposals"),
        Some((count - MAX_PROPOSALS_TO_CHECK).to_string().as_str())
    );
    assert_eq!(gated(&deps).len() as u64, MAX_PROPOSALS_TO_CHECK - 1);

    // A proposal left unclassified still cannot execute.
    let mut env = env;
    env.block.height += 1;
    set_status(&host, count, Status::Executed);
    assert!(hook(deps.as_mut(), &env, &msgs_of(&host, count)).is_err());

    // The reviewed range itself has to fit the window.
    let (mut deps, env, host, mut payload) = fixture();
    for _ in 0..MAX_PROPOSALS_TO_CHECK {
        push(&host, env.block.height - 1, Status::Executed);
    }
    let MigrateMsg::AdoptPhoenix4856 {
        expected_proposal_count,
        ..
    } = &mut payload
    else {
        panic!("expected adoption fixture")
    };
    *expected_proposal_count = MAX_PROPOSALS_TO_CHECK + 1;
    assert!(migrate(deps.as_mut(), env, payload)
        .unwrap_err()
        .to_string()
        .contains("reviewed count exceeds scan window"));
}

#[cfg(not(feature = "phoenix-rotation"))]
#[test]
fn default_build_classifies_the_rest_at_the_first_execution() {
    let (mut deps, env, host, payload) = fixture();
    for _ in 0..MAX_PROPOSALS_TO_CHECK + 100 {
        push(&host, env.block.height - 1, Status::Open);
    }
    let count = host.borrow().proposals.len() as u64;
    migrate(deps.as_mut(), env.clone(), payload).unwrap();
    let mut env = env;
    env.block.height += 1;
    assert!(hook(deps.as_mut(), &env, &fixture_msg("later")).is_ok());
    assert_eq!(cursor(&deps), count);
    assert_eq!(gated(&deps).len() as u64, count - 1);
}

#[cfg(feature = "phoenix-rotation")]
#[test]
fn governance_build_classifies_the_rest_by_checkpoint() {
    let (mut deps, env, host, payload) = fixture();
    for _ in 0..2 * MAX_PROPOSALS_TO_CHECK + 1 {
        push(&host, env.block.height - 1, Status::Open);
    }
    let count = host.borrow().proposals.len() as u64;
    migrate(deps.as_mut(), env.clone(), payload).unwrap();
    {
        let mut h = host.borrow_mut();
        h.core_admin = GOV.to_owned();
        h.members.remove(0);
        h.config.threshold = Threshold::AbsoluteCount {
            threshold: YES_WEIGHT,
        };
    }
    let mut env = env;
    env.block.height += 1;
    // More is left than one execution classifies, so executions wait.
    assert!(hook(deps.as_mut(), &env, &fixture_msg("later"))
        .unwrap_err()
        .to_string()
        .contains("checkpoint history"));
    let mut calls = 0;
    while cursor(&deps) < count {
        checkpoint(deps.as_mut(), &env);
        calls += 1;
        assert!(calls <= count / PROPOSALS_PER_CHECKPOINT + 1);
    }
    assert!(hook(deps.as_mut(), &env, &fixture_msg("later")).is_ok());
    assert_eq!(gated(&deps).len() as u64, count - 1);
}

#[cfg(feature = "phoenix-rotation")]
#[test]
fn ordinary_proposals_cannot_shorten_voting_periods_under_a_veto() {
    let (mut deps, mut env, host) = settled(&[]);
    env.block.height += 1;
    let veto = Some(VetoConfig {
        timelock_duration: Duration::Time(60),
        vetoer: GOV.to_owned(),
        early_execute: false,
        veto_before_passed: true,
    });
    let max = host.borrow().config.max_voting_period;
    let min = Some(Duration::Time(3600));
    host.borrow_mut().config.veto = veto.clone();
    host.borrow_mut().config.min_voting_period = min;
    hook(deps.as_mut(), &env, &fixture_msg("ordinary")).unwrap();
    let changed = |deps: DepsMut| {
        finish_guard(deps, &env)
            .unwrap_err()
            .to_string()
            .contains("voting periods changed under a veto")
    };

    host.borrow_mut().config.max_voting_period = Duration::Time(1);
    assert!(changed(deps.as_mut()));
    host.borrow_mut().config.max_voting_period = max;
    host.borrow_mut().config.min_voting_period = None;
    assert!(changed(deps.as_mut()));
    host.borrow_mut().config.min_voting_period = min;

    // A proposal created with other periods while the batch ran is refused too.
    let id = push(&host, env.block.height, Status::Open);
    let saved = |expiration, min_voting_period| {
        let mut h = host.borrow_mut();
        let proposal = &mut h.proposals.last_mut().unwrap().proposal;
        proposal.veto = veto.clone();
        proposal.expiration = expiration;
        proposal.min_voting_period = min_voting_period;
    };
    let expected = format!("proposal {id} voting periods differ");
    let short = Duration::Time(1).after(&env.block);
    let full = max.after(&env.block);
    let floor = min.map(|min| min.after(&env.block));
    for (expiration, min_voting_period) in [(short, floor), (full, None)] {
        saved(expiration, min_voting_period);
        assert!(finish_guard(deps.as_mut(), &env)
            .unwrap_err()
            .to_string()
            .contains(&expected));
    }
    saved(full, floor);
    assert_eq!(finish_guard(deps.as_mut(), &env).unwrap(), Response::new());

    // Without a veto the DAO keeps control of its voting periods.
    let (mut deps, mut env, host) = settled(&[]);
    env.block.height += 1;
    hook(deps.as_mut(), &env, &fixture_msg("ordinary")).unwrap();
    host.borrow_mut().config.max_voting_period = Duration::Time(1);
    assert_eq!(finish_guard(deps.as_mut(), &env).unwrap(), Response::new());
}
