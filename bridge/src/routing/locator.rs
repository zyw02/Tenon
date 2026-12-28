//! A hint narrows the set of peers to inspect. It never names a socket,
//! supplies a grant or substitutes for confirmation of the full instance ID.
//! Older gateways issue bare random IDs and use the ordinary pool search.
use super::{InstanceId, Result, RouteError};
use siphasher::sip::SipHasher24;

// The nonce is public and retains the full 128 random bits of an activation.
// SipHash-2-4 is only a portable, per-activation fingerprint of the authenticated
// peer name. It is not a MAC and provides neither secrecy nor authority.
struct Hint {
    nonce: [u8; 16],
    tag: u64,
}

fn fingerprint(nonce: &[u8; 16], peer: &str) -> u64 {
    SipHasher24::new_with_key(nonce).hash(peer.as_bytes())
}

fn encode(nonce: [u8; 16], peer: &str) -> InstanceId {
    let tag = fingerprint(&nonce, peer);
    let id = u128::from_be_bytes(nonce);
    InstanceId::from_host(format!("r1.{id:032x}.{tag:016x}"))
}

pub(super) fn issue(peer: &str) -> Result<InstanceId> {
    let mut nonce = [0; 16];
    getrandom::getrandom(&mut nonce)?;
    Ok(encode(nonce, peer))
}

impl Hint {
    fn parse(id: &InstanceId) -> Result<Option<Self>> {
        let Some(rest) = id.as_str().strip_prefix("r1.") else {
            return Ok(None);
        };
        let (nonce, tag) = rest.split_once('.').ok_or(RouteError::Unavailable)?;
        if nonce.len() != 32
            || tag.len() != 16
            || !nonce
                .bytes()
                .chain(tag.bytes())
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(RouteError::Unavailable.into());
        }
        Ok(Some(Self {
            nonce: u128::from_str_radix(nonce, 16)?.to_be_bytes(),
            tag: u64::from_str_radix(tag, 16)?,
        }))
    }

    fn matches(&self, peer: &str) -> bool {
        fingerprint(&self.nonce, peer) == self.tag
    }
}

/// Match only names in this pool's current imports. Do not choose a first
/// match on ambiguity, or broadcast a tagged miss to unrelated peers.
pub(super) fn resolve<'a>(id: &InstanceId, peers: &'a [String]) -> Result<Option<&'a str>> {
    let Some(hint) = Hint::parse(id)? else {
        return Ok(None);
    };
    let mut matches = peers.iter().filter(|p| hint.matches(p));
    let peer = matches.next().ok_or(RouteError::Unavailable)?;
    if matches.next().is_some() {
        return Err(RouteError::Denied.into());
    }
    Ok(Some(peer))
}

/// Apply the same origin check to ordinary lists and directed inspections.
pub(super) fn consistent(id: &InstanceId, peer: &str) -> bool {
    Hint::parse(id).is_ok_and(|hint| hint.is_none_or(|h| h.matches(peer)))
}

/// A current-format locator may direct a call to the resident gateway.
/// The gateway still verifies the entire instance ID before admission.
pub(super) fn tagged_for(id: &InstanceId, peer: &str) -> Result<bool> {
    Ok(Hint::parse(id)?.is_some_and(|hint| hint.matches(peer)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tagged_locators_narrow_only_to_a_unique_import() {
        let peers = ["one".into(), "two".into()];
        let id = encode([7; 16], "two");
        assert_eq!(resolve(&id, &peers).unwrap(), Some("two"));
        assert!(consistent(&id, "two"));
        assert!(!consistent(&id, "one"));
        assert!(resolve(&id, &peers[..1]).is_err());
        assert!(resolve(&id, &["two".into(), "two".into()]).is_err());
        let old = InstanceId::from_host("0123456789abcdef0123456789abcdef".into());
        assert_eq!(resolve(&old, &peers).unwrap(), None);
        assert!(consistent(&old, "one"));
        for bad in [
            "r1.",
            "r1.一.二",
            "r1.ffffffffffffffffffffffffffffffff.+000000000000000",
        ] {
            let invalid = InstanceId::from_host(bad.into());
            assert!(resolve(&invalid, &peers).is_err());
            assert!(!consistent(&invalid, "two"));
        }
    }
}
