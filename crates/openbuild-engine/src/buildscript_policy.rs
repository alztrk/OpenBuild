//! Code-execution policy for build scripts and proc-macros.
//!
//! By default everything runs (Cargo parity). When
//! `OPENBUILD_BUILDSCRIPT_ALLOW` is set, only the listed packages'
//! build scripts execute; the value `none` denies all of them. Denied
//! scripts compile but never run, and the engine proceeds with an empty
//! [`BuildScriptOutput`](openbuild_buildscript::BuildScriptOutput) — the
//! dependent crate then compiles without the script's cfgs/env, which
//! fails loudly for scripts the crate truly needs while keeping
//! untrusted scripts from executing arbitrary code.
//!
//! `OPENBUILD_PROCMACRO_ALLOW` works the same way for proc-macro crates:
//! a denied proc-macro fails the build up front, before rustc can load
//! it. Network egress of allowed code is **not** filtered (that would
//! need an OS sandbox); the allowlists control *which* untrusted code
//! gets to execute at all.

use std::collections::BTreeSet;

/// Environment variable carrying the comma-separated allowlist.
pub const ENV_VAR: &str = "OPENBUILD_BUILDSCRIPT_ALLOW";

/// Parses an allowlist value: `None` (unset) allows everything, `none`
/// (any case) allows nothing, anything else is the package-name set.
#[must_use]
pub fn parse_allow_list(value: Option<&str>) -> Option<BTreeSet<String>> {
    let value = value?.trim();
    if value.eq_ignore_ascii_case("none") {
        return Some(BTreeSet::new());
    }
    Some(
        value
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
    )
}

/// The allowlist from the process environment (parsed on each call so
/// tests and embeddings stay consistent).
#[must_use]
pub fn allow_list() -> Option<BTreeSet<String>> {
    parse_allow_list(std::env::var(ENV_VAR).ok().as_deref())
}

/// Whether executing `package`'s build script is denied by policy.
#[must_use]
pub fn is_denied(package: &str) -> bool {
    is_denied_from(allow_list().as_ref(), package)
}

/// Environment variable carrying the proc-macro allowlist.
pub const PROCMACRO_ENV_VAR: &str = "OPENBUILD_PROCMACRO_ALLOW";

/// Whether building/loading `package`'s proc-macro is denied by policy.
#[must_use]
pub fn proc_macro_denied(package: &str) -> bool {
    is_denied_from(
        parse_allow_list(std::env::var(PROCMACRO_ENV_VAR).ok().as_deref()).as_ref(),
        package,
    )
}

/// Policy check against an explicit allowlist (`None` allows all).
#[must_use]
pub fn is_denied_from(allowed: Option<&BTreeSet<String>>, package: &str) -> bool {
    allowed.is_some_and(|allowed| !allowed.contains(package))
}

#[cfg(test)]
mod tests {
    use super::{is_denied_from, parse_allow_list};
    use std::collections::BTreeSet;

    #[test]
    fn unset_allows_everything() {
        assert_eq!(parse_allow_list(None), None);
        assert!(!is_denied_from(None, "anything"));
    }

    #[test]
    fn none_denies_everything() {
        let none = parse_allow_list(Some("none"));
        assert_eq!(none, Some(BTreeSet::new()));
        assert!(is_denied_from(none.as_ref(), "serde"));
        assert!(is_denied_from(
            parse_allow_list(Some("NONE")).as_ref(),
            "serde"
        ));
    }

    #[test]
    fn list_allows_only_named_packages() {
        let list = parse_allow_list(Some("serde, anyhow"));
        assert!(!is_denied_from(list.as_ref(), "serde"));
        assert!(!is_denied_from(list.as_ref(), "anyhow"));
        assert!(is_denied_from(list.as_ref(), "evil-crate"));
    }
}
