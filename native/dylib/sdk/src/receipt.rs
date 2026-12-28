//! Interrupting an owner-channel request is distinct from receiving a
//! negative reply. The channel sender knows only whether ownership moved.
#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

#[cfg_attr(verus_keep_ghost, verus_spec(unknown =>
    ensures
        unknown <==> submitted && !read_only,
        !submitted ==> !unknown,
        unknown ==> submitted,
))]
pub(crate) fn uncertain(submitted: bool, read_only: bool) -> bool {
    submitted && !read_only
}
