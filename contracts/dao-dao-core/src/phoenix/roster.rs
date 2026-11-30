//! The reviewed director roster, fixed when this build is made.
//!
//! Adoption removes [`OUTGOING`] and keeps every other seat. The migration
//! message carries no addresses, so a proposal payload cannot redirect the
//! migration to a different roster. A roster that changes during the vote
//! makes adoption fail instead of removing someone else.

/// The director seats at the review snapshot, from the DAO's membership
/// list (`ListMembers`, four seats of weight 25) cross-checked against the
/// director profile record in the Phoenix foundation audit.
pub(crate) const MEMBERS: [&str; 4] = [
    // 0xPhilipp. Proposal 4856 removes this seat.
    "terra1gaxzcygjyz7gq8gq9tjy02qq38kcf84um9wy0a",
    // Rose
    "terra14p3mc04s7jcaxvvetlzehvhx9gdx6w4nm3zzw3",
    // Vini
    "terra18ruqkccl5tp493uhvra0u6jylrzq8t8dv5qs4c",
    // MB
    "terra1vv9zaygt7csc4wnufwk4snq2jle2sdh73vml73",
];

/// The single seat the implementation record removes.
pub(crate) const OUTGOING: &str = "terra1gaxzcygjyz7gq8gq9tjy02qq38kcf84um9wy0a";

/// True only while the constants above are placeholders. The placeholder
/// strings are valid bech32, so address validation does not reject them;
/// `migrate` checks this flag and refuses to adopt while it is set.
pub(crate) const IS_PLACEHOLDER: bool = false;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn roster_is_filled_in() {
        assert!(
            !IS_PLACEHOLDER,
            "roster.rs still holds placeholders; add the four director addresses"
        );
    }

    #[test]
    fn roster_is_well_formed() {
        let mut seen = std::collections::BTreeSet::new();
        for member in MEMBERS {
            assert!(seen.insert(member), "duplicate director {member}");
        }
        assert!(
            MEMBERS.contains(&OUTGOING),
            "outgoing must be one of the reviewed seats"
        );
    }
}
