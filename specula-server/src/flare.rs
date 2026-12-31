//! Who a flare's rate limit is counted against (`[chat] flare_*`,
//! checked in `Hub::flare_from_*`).

#[derive(Clone, PartialEq, Eq, Hash)]
pub enum Sender {
    Seat(u32),
    Visitor(String),
    /// Shared by every observer of a match: a per-cookie limit alone is not
    /// reliable.
    Observers,
}
