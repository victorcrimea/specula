/// What a visitor is called in a match (D10). The rule is the vanilla
/// lobby's for a new account (`gui/prelobby/common/credentials/
/// credentials.js`), so a name reads the same as in the vanilla lobby and
/// cannot impersonate another by look-alike characters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Nickname(String);

pub const MIN_LENGTH: usize = 3;
pub const MAX_LENGTH: usize = 20;

impl Nickname {
    /// `/^(?=.*[a-z])[a-z0-9._-]{3,20}$/i`.
    pub fn parse(text: &str) -> Option<Nickname> {
        let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
        let valid = (MIN_LENGTH..=MAX_LENGTH).contains(&text.len())
            && text.chars().all(allowed)
            && text.chars().any(|c| c.is_ascii_alphabetic());
        valid.then(|| Nickname(text.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

use std::collections::HashSet;

/// `nickname` with a `_N` suffix, N from 2, if its lower-cased form is in
/// `taken` (D10); a suffixed name may pass `MAX_LENGTH`, as the limit is on
/// what a visitor types, and cutting the name could make it another's.
pub fn suffix_against(taken: &HashSet<String>, nickname: Nickname) -> Nickname {
    if !taken.contains(&nickname.0.to_ascii_lowercase()) {
        return nickname;
    }
    let mut count = 2;
    loop {
        let candidate = format!("{}_{count}", nickname.0);
        if !taken.contains(&candidate.to_ascii_lowercase()) {
            return Nickname(candidate);
        }
        count += 1;
    }
}
