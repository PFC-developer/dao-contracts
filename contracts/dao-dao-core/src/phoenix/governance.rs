#[cfg(feature = "phoenix-rotation")]
use cosmwasm_std::{CosmosMsg, Empty};
use cosmwasm_std::{Storage, Timestamp};
use cw4::Member;
use std::collections::{BTreeMap, BTreeSet};

use super::*;

const SEND_DELAY_SECONDS: u64 = 48 * 60 * 60;
pub(super) const MAX_MEMBERS: usize = 5;
const MAX_MEMBERSHIP_CHANGES: usize = 12;
#[cfg(feature = "phoenix-rotation")]
pub(super) const MAX_REPAIR_MEMBERS: usize = MAX_MEMBERS + MAX_MEMBERSHIP_CHANGES;
const SEND_ACTIVE_AT: Item<Timestamp> = Item::new("governance_send_active_at");
/// The roster before a governance send, held until its last message completes.
#[cfg(feature = "phoenix-rotation")]
const SEND_ROSTER: Item<PayloadKey> = Item::new("governance_send_roster_v2");
// The group returns at most this many members per page.
#[cfg(feature = "phoenix-rotation")]
const ROSTER_PAGE: u32 = 30;
pub(super) const SEAT: Item<GovernanceSeat> = Item::new("governance_seat");

#[cw_serde]
pub enum MigrationAdmin {
    /// The core stays its own host admin, so the DAO keeps upgrade authority.
    /// An ordinary proposal can then migrate the core or reassign its admin,
    /// which removes every governance control in this build. Those controls
    /// are binding only once the admin is governance: choose `GovernanceOnly`,
    /// or have governance call `SetMigrationAdmin` afterwards.
    KeepCurrentAdmin,
    GovernanceOnly,
}

#[cw_serde]
pub struct GovernanceSeat {
    pub address: String,
    /// Observed code ID, retained for compatibility with existing seat records.
    #[serde(default)]
    pub code_id: u64,
}

#[cw_serde]
pub struct GovernanceOptions {
    pub migration_admin: MigrationAdmin,
    /// Whether to schedule send-as-DAO activation at migration time.
    #[serde(default)]
    pub allow_send_as_dao: bool,
    /// An optional, reviewed governance voting proxy.
    pub seat: Option<GovernanceSeat>,
    /// Record the seat as the proposal vetoer without adding it to the group.
    /// Requires `seat` and a `veto` whose vetoer is the seat.
    #[serde(default)]
    pub seat_veto_only: bool,
    /// Additional membership changes applied together with the required removal.
    #[serde(default)]
    pub membership_changes: Vec<MemberChange>,
    /// Veto configuration for newly created proposals.
    pub veto: Option<VetoConfig>,
}

#[cw_serde]
pub enum MemberChange {
    Add { address: String, weight: u64 },
    Remove { address: String },
    Reweight { address: String, weight: u64 },
}

#[derive(serde::Deserialize)]
struct SeatConfig {
    dao: String,
    group: String,
    proposal_module: String,
    seat_weight: u64,
    response_blocks: u64,
}

#[cw_serde]
enum SeatQuery {
    Config {},
}

pub(super) fn check_seat(deps: Deps, seat: &GovernanceSeat) -> StdResult<u64> {
    let address = deps.api.addr_validate(&seat.address)?;
    require(
        address.as_str() != CORE && address.as_str() != GOV,
        "expected separate governance seat",
    )?;
    let info = deps.querier.query_wasm_contract_info(&address)?;
    require(
        info.admin.is_none() || info.admin.as_deref() == Some(GOV),
        "unexpected seat admin",
    )?;
    let cfg: SeatConfig = deps
        .querier
        .query_wasm_smart(&address, &SeatQuery::Config {})?;
    require(
        cfg.dao == CORE
            && cfg.group == GROUP
            && cfg.proposal_module == PROPOSAL
            && cfg.seat_weight == SEAT_WEIGHT
            && cfg.response_blocks > 0,
        "unexpected governance seat binding",
    )?;
    Ok(cfg.response_blocks)
}

pub(super) fn is_phoenix(env: &Env) -> bool {
    env.block.chain_id == "phoenix-1" && env.contract.address.as_str() == CORE
}

pub(super) fn check_context(env: &Env) -> StdResult<()> {
    require(is_phoenix(env), "unexpected chain or core")
}

pub(super) fn set_send_enabled(
    storage: &mut dyn Storage,
    now: Timestamp,
    enabled: bool,
) -> StdResult<Response> {
    if !enabled {
        SEND_ACTIVE_AT.remove(storage);
        return Ok(Response::new().add_attribute("action", "disable_governance_send"));
    }
    let active_at = match SEND_ACTIVE_AT.may_load(storage)? {
        Some(active_at) => active_at,
        None => {
            let active_at = now.plus_seconds(SEND_DELAY_SECONDS);
            SEND_ACTIVE_AT.save(storage, &active_at)?;
            active_at
        }
    };
    Ok(Response::new()
        .add_attribute("action", "schedule_governance_send")
        .add_attribute("active_at", active_at.seconds().to_string()))
}

#[cfg(feature = "phoenix-rotation")]
fn is_group_member(deps: Deps, address: &str) -> StdResult<bool> {
    let member: MemberResponse = deps.querier.query_wasm_smart(
        GROUP,
        &Cw4QueryMsg::Member {
            addr: address.to_owned(),
            at_height: None,
        },
    )?;
    Ok(member.weight.is_some())
}

/// Re-approve the stored seat after its code changes, or replace or clear a
/// seat that holds no group membership. Seating and unseating stay with the
/// membership actions, so a seat address can never be left counted as a director.
#[cfg(feature = "phoenix-rotation")]
pub(super) fn set_seat(deps: DepsMut, seat: Option<GovernanceSeat>) -> StdResult<Response> {
    let current = SEAT.may_load(deps.storage)?;
    let Some(seat) = seat else {
        let current =
            current.ok_or_else(|| StdError::generic_err("no governance seat is stored"))?;
        require(
            !is_group_member(deps.as_ref(), &current.address)?,
            "unseat before clearing the seat",
        )?;
        SEAT.remove(deps.storage);
        return Ok(Response::new()
            .add_attribute("action", "clear_governance_seat")
            .add_attribute("seat", current.address));
    };
    let seat = GovernanceSeat {
        address: deps.api.addr_validate(&seat.address)?.into_string(),
        code_id: deps
            .querier
            .query_wasm_contract_info(&seat.address)?
            .code_id,
    };
    let response_blocks = check_seat(deps.as_ref(), &seat)?;
    let seated = is_group_member(deps.as_ref(), &seat.address)?;
    if current.as_ref().map(|c| c.address.as_str()) != Some(seat.address.as_str()) {
        let previous_seated = match &current {
            Some(current) => is_group_member(deps.as_ref(), &current.address)?,
            None => false,
        };
        require(
            !previous_seated && !seated,
            "unseat before changing the seat address",
        )?;
    }
    SEAT.save(deps.storage, &seat)?;
    let mut response = Response::new()
        .add_attribute("action", "set_governance_seat")
        .add_attribute("seat", seat.address)
        .add_attribute("code_id", seat.code_id.to_string());
    // New seat code can report a different response window. A seated seat's
    // window must still fit the voting rules it was seated under.
    if seated {
        let mut cfg: ProposalConfig = deps
            .querier
            .query_wasm_smart(PROPOSAL, &ProposalQuery::Config {})?;
        require(cfg.dao == CORE, "proposal module DAO changed")?;
        let previous = cfg.clone();
        configure_voting_seat(&mut cfg, Some(response_blocks))?;
        if cfg != previous {
            response = response
                .add_message(WasmMsg::Execute {
                    contract_addr: PROPOSAL.to_owned(),
                    msg: to_json_binary(&ProposalExecute::UpdateConfig(cfg))?,
                    funds: vec![],
                })
                .add_attribute("disabled_revoting", "true");
        }
    }
    Ok(response)
}

// The send path must work on a roster that needs repair, so this neither
// validates the roster nor rejects an oversized one.
#[cfg(feature = "phoenix-rotation")]
fn roster_fingerprint(deps: Deps) -> StdResult<PayloadKey> {
    let mut start_after: Option<String> = None;
    let mut digest = Sha256::new();
    loop {
        let roster: MemberListResponse = deps.querier.query_wasm_smart(
            GROUP,
            &Cw4QueryMsg::ListMembers {
                start_after: start_after.clone(),
                limit: Some(ROSTER_PAGE),
            },
        )?;
        digest.update(to_json_vec(&roster.members)?);
        if roster.members.len() < ROSTER_PAGE as usize {
            return Ok(digest.finalize().into());
        }
        let next = &roster.members.last().expect("full roster page").addr;
        require(
            start_after.as_ref() < Some(next),
            "membership pagination did not advance",
        )?;
        start_after = Some(next.clone());
    }
}

/// Dispatch governance's messages as the DAO. A reply after the last message
/// sets a membership boundary if they changed the roster.
#[cfg(feature = "phoenix-rotation")]
pub(super) fn send_as_dao(
    deps: DepsMut,
    now: Timestamp,
    msgs: Vec<CosmosMsg<Empty>>,
) -> StdResult<Response> {
    require(
        SEND_ACTIVE_AT
            .may_load(deps.storage)?
            .is_some_and(|active_at| now >= active_at),
        "governance send is disabled or pending",
    )?;
    require(!msgs.is_empty(), "expected at least one message")?;
    let roster = roster_fingerprint(deps.as_ref())?;
    SEND_ROSTER.save(deps.storage, &roster)?;
    let mut response = Response::new()
        .add_attribute("action", "governance_send")
        .add_messages(msgs);
    let last = response
        .messages
        .last_mut()
        .expect("checked nonempty messages");
    last.id = SEND_REPLY_ID;
    last.reply_on = cosmwasm_std::ReplyOn::Success;
    Ok(response)
}

/// Runs after the last message of a governance send. Proposals that
/// snapshotted the previous roster must not execute under a changed one.
#[cfg(feature = "phoenix-rotation")]
pub(super) fn send_reply(deps: DepsMut, env: &Env) -> StdResult<Response> {
    let before = SEND_ROSTER.load(deps.storage)?;
    SEND_ROSTER.remove(deps.storage);
    if roster_fingerprint(deps.as_ref())? == before {
        return Ok(Response::new());
    }
    let boundary = BOUNDARY.load(deps.storage)?;
    let gated = plan_boundary(
        deps.as_ref(),
        boundary.proposal_count,
        boundary.proposal_count,
    )?
    .save(deps.storage, env.block.height)?;
    Ok(gated_attribute(
        Response::new().add_attribute("membership_boundary", env.block.height.to_string()),
        &gated,
    ))
}

#[cfg(feature = "phoenix-rotation")]
pub(super) fn current_members(deps: Deps, max_members: usize) -> StdResult<Vec<Member>> {
    let roster: MemberListResponse = deps.querier.query_wasm_smart(
        GROUP,
        &Cw4QueryMsg::ListMembers {
            start_after: None,
            limit: Some(max_members as u32 + 1),
        },
    )?;
    require(
        roster.members.len() <= max_members,
        "too many group members",
    )?;
    Ok(roster.members)
}

#[cfg(feature = "phoenix-rotation")]
pub(super) fn check_current_roster(deps: Deps) -> StdResult<Vec<Member>> {
    let members = current_members(deps, MAX_MEMBERS)?;
    let roster = members
        .iter()
        .map(|member| (member.addr.clone(), member.weight))
        .collect();
    validate_roster(&roster, SEAT.may_load(deps.storage)?.as_ref())?;
    Ok(members)
}

#[cfg(feature = "phoenix-rotation")]
pub(super) fn has_seat(storage: &dyn Storage, members: &[Member]) -> StdResult<bool> {
    Ok(SEAT
        .may_load(storage)?
        .is_some_and(|seat| members.iter().any(|member| member.addr == seat.address)))
}

/// The reviewed roster must be the current one. It is not compared with the
/// block-start snapshot: every roster change sets a boundary at its own
/// height, which already blocks the proposals that snapshot this block, and
/// the comparison would make a second membership action in one block fail.
#[cfg(feature = "phoenix-rotation")]
pub(super) fn reviewed_roster(deps: Deps, expected: &[Member]) -> StdResult<BTreeMap<String, u64>> {
    require(
        expected.len() <= MAX_REPAIR_MEMBERS,
        "too many reviewed members",
    )?;
    let mut roster = BTreeMap::new();
    for m in expected {
        let addr = deps.api.addr_validate(&m.addr)?.into_string();
        require(
            roster.insert(addr, m.weight).is_none(),
            "invalid reviewed members",
        )?;
    }
    let actual = current_members(deps, MAX_REPAIR_MEMBERS)?;
    require(
        actual.len() == roster.len()
            && actual
                .iter()
                .all(|m| roster.get(&m.addr) == Some(&m.weight)),
        "current roster or weights changed",
    )?;
    Ok(roster)
}

pub(super) struct MembershipPlan {
    pub message: GroupExecute,
    pub directors: usize,
    pub response_blocks: Option<u64>,
}

pub(super) fn configure_voting_seat(
    cfg: &mut ProposalConfig,
    response_blocks: Option<u64>,
) -> StdResult<()> {
    if let Some(response_blocks) = response_blocks {
        // For height-based proposals the response window must end before the
        // last voting block. A time-based period cannot be compared with a
        // window in blocks without assuming a block time, so it is not
        // checked: the reviewer has to choose a window that is safely shorter
        // than the voting period at the chain's slowest expected block time.
        if let Duration::Height(voting_blocks) = cfg.max_voting_period {
            require(
                voting_blocks > response_blocks,
                "voting period must outlast response window",
            )?;
        }
        cfg.allow_revoting = false;
    }
    Ok(())
}

pub(super) fn plan_membership(
    deps: Deps,
    mut roster: BTreeMap<String, u64>,
    changes: Vec<MemberChange>,
    seat: Option<&GovernanceSeat>,
) -> StdResult<MembershipPlan> {
    require(
        (1..=MAX_MEMBERSHIP_CHANGES).contains(&changes.len()),
        "invalid membership change count",
    )?;
    let mut seen = BTreeSet::new();
    let mut add = Vec::new();
    let mut remove = Vec::new();
    for change in changes {
        let addr = match &change {
            MemberChange::Add { address, .. }
            | MemberChange::Remove { address }
            | MemberChange::Reweight { address, .. } => {
                deps.api.addr_validate(address)?.into_string()
            }
        };
        require(seen.insert(addr.clone()), "duplicate membership operation")?;
        match change {
            MemberChange::Add { weight, .. } => {
                require(
                    weight > 0 && !roster.contains_key(&addr),
                    "invalid new member",
                )?;
                roster.insert(addr.clone(), weight);
                add.push(Member { addr, weight });
            }
            MemberChange::Reweight { weight, .. } => {
                require(
                    weight > 0 && roster.get(&addr).is_some_and(|&old| old != weight),
                    "invalid member reweight",
                )?;
                roster.insert(addr.clone(), weight);
                add.push(Member { addr, weight });
            }
            MemberChange::Remove { .. } => {
                require(
                    roster.remove(&addr).is_some(),
                    "member to remove is missing",
                )?;
                remove.push(addr);
            }
        }
    }
    let directors = validate_roster(&roster, seat)?;
    // A seat whose code or admin changed can still be removed.
    let response_blocks = seat
        .filter(|seat| roster.contains_key(&seat.address))
        .map(|seat| check_seat(deps, seat))
        .transpose()?;
    Ok(MembershipPlan {
        message: GroupExecute::UpdateMembers { add, remove },
        directors,
        response_blocks,
    })
}

fn validate_roster(
    roster: &BTreeMap<String, u64>,
    seat: Option<&GovernanceSeat>,
) -> StdResult<usize> {
    require(
        !roster.contains_key(CORE) && !roster.contains_key(GOV),
        "reserved membership address",
    )?;
    require(
        roster.values().all(|&weight| weight > 0),
        "expected positive member weights",
    )?;
    let seat_address = seat.map(|seat| seat.address.as_str());
    let chain_seated = seat_address.is_some_and(|address| roster.contains_key(address));
    let mut directors: Vec<_> = roster
        .iter()
        .filter(|(addr, _)| Some(addr.as_str()) != seat_address)
        .map(|(_, &weight)| u128::from(weight))
        .collect();
    directors.sort_unstable_by(|a, b| b.cmp(a));
    // The seat contract serves four or five members in total, itself included.
    if chain_seated {
        require(
            matches!(directors.len(), 3..=4),
            "expected three or four directors with the seat",
        )?;
    } else {
        require(
            (3..=MAX_MEMBERS).contains(&directors.len()),
            "expected three to five directors",
        )?;
    }
    require(
        directors[0] + directors[1] < YES_WEIGHT.u128()
            && directors.iter().sum::<u128>() >= YES_WEIGHT.u128()
            && roster.values().map(|&w| u128::from(w)).sum::<u128>() <= u128::from(u64::MAX),
        "weights must need three directors to pass",
    )?;
    if chain_seated {
        require(
            roster.values().all(|&w| w == SEAT_WEIGHT),
            "tie-break needs equal seat weights",
        )?;
    }
    Ok(directors.len())
}
