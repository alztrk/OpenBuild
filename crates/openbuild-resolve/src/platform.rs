//! Target platform and `cfg()` evaluation.

use cfg_expr::targets::get_builtin_target_by_triple;
use cfg_expr::{Expression, Predicate};

use crate::error::ResolveError;

/// A target platform used to evaluate `cfg()` expressions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Platform {
    triple: String,
}

impl Platform {
    /// Host platform of the running binary.
    #[must_use]
    pub fn host() -> Self {
        Self {
            triple: cfg_expr::target_lexicon::Triple::host().to_string(),
        }
    }

    /// Creates a platform for a known target triple.
    pub fn from_triple(triple: &str) -> Result<Self, ResolveError> {
        if get_builtin_target_by_triple(triple).is_none() {
            return Err(ResolveError::UnknownTarget {
                triple: triple.to_owned(),
            });
        }

        Ok(Self {
            triple: triple.to_owned(),
        })
    }

    /// Creates a platform from a custom target-spec JSON document (the
    /// format `rustc --target <file>.json` accepts). The platform is
    /// derived from the spec's `arch`/`vendor`/`os`/`env` fields and
    /// validated against the builtin target table.
    pub fn from_spec_json(spec: &str) -> Result<Self, ResolveError> {
        let value: serde_json::Value =
            serde_json::from_str(spec).map_err(|source| ResolveError::LockEntry {
                entry: "target-spec".to_owned(),
                message: format!("invalid target-spec JSON: {source}"),
            })?;
        let field = |name: &str| {
            value
                .get(name)
                .and_then(serde_json::Value::as_str)
                .filter(|text| !text.is_empty())
                .unwrap_or_default()
                .to_owned()
        };
        let arch = field("arch");
        if arch.is_empty() {
            return Err(ResolveError::LockEntry {
                entry: "target-spec".to_owned(),
                message: "target-spec JSON has no `arch` field".to_owned(),
            });
        }
        let mut parts = vec![arch, field("vendor")];
        // Builtin triples spell macOS as `darwin`; specs spell it `macos`.
        let os = field("os");
        parts.push(if os == "macos" {
            "darwin".to_owned()
        } else {
            os
        });
        let env = field("env");
        if !env.is_empty() {
            parts.push(env);
        }
        let triple = parts
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("-");
        Self::from_triple(&triple)
    }

    /// The target triple.
    #[must_use]
    pub fn triple(&self) -> &str {
        &self.triple
    }

    /// Evaluates a `cfg(...)` expression (or bare predicate) against this
    /// platform.
    ///
    /// Predicates that depend on the build itself (`test`, `debug_assertions`,
    /// `proc_macro`, feature and target-feature flags) evaluate to false.
    pub fn matches(&self, expression: &str) -> Result<bool, ResolveError> {
        let target = get_builtin_target_by_triple(&self.triple).ok_or_else(|| {
            ResolveError::UnknownTarget {
                triple: self.triple.clone(),
            }
        })?;

        let parsed = Expression::parse(expression).map_err(|source| ResolveError::InvalidCfg {
            expr: expression.to_owned(),
            source,
        })?;

        Ok(parsed.eval(|predicate| match predicate {
            Predicate::Target(target_predicate) => target_predicate.matches(target),
            _ => false,
        }))
    }

    /// Whether a `[target.<key>]` table applies to this platform.
    ///
    /// `cfg(...)` keys are evaluated; any other key must equal the target
    /// triple.
    pub fn applies(&self, key: &str) -> Result<bool, ResolveError> {
        if key.starts_with("cfg(") {
            self.matches(key)
        } else {
            Ok(key == self.triple)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Platform;

    #[test]
    fn builds_platform_from_custom_spec_json() {
        let windows = Platform::from_spec_json(
            r#"{"arch":"x86_64","vendor":"pc","os":"windows","env":"msvc","abi":""}"#,
        )
        .expect("windows spec");
        assert_eq!(windows.triple(), "x86_64-pc-windows-msvc");
        assert!(windows.matches("cfg(windows)").expect("cfg"));

        let macos = Platform::from_spec_json(
            r#"{"arch":"aarch64","vendor":"apple","os":"macos","env":""}"#,
        )
        .expect("macos spec");
        assert_eq!(macos.triple(), "aarch64-apple-darwin");

        let linux = Platform::from_spec_json(
            r#"{"arch":"x86_64","vendor":"unknown","os":"linux","env":"gnu"}"#,
        )
        .expect("linux spec");
        assert_eq!(linux.triple(), "x86_64-unknown-linux-gnu");

        assert!(Platform::from_spec_json("not json").is_err());
        assert!(Platform::from_spec_json(r#"{"os":"windows"}"#).is_err());
        assert!(Platform::from_spec_json(r#"{"arch":"sparc","os":"windows"}"#).is_err());
    }

    #[test]
    fn evaluates_cfg_expressions() {
        let windows = Platform::from_triple("x86_64-pc-windows-msvc").expect("known triple");
        let linux = Platform::from_triple("x86_64-unknown-linux-gnu").expect("known triple");

        assert!(windows.matches("cfg(windows)").expect("valid cfg"));
        assert!(!windows.matches("cfg(unix)").expect("valid cfg"));
        assert!(
            windows
                .matches(r#"cfg(all(windows, target_arch = "x86_64"))"#)
                .expect("valid cfg")
        );

        assert!(linux.matches("cfg(unix)").expect("valid cfg"));
        assert!(!linux.matches("cfg(windows)").expect("valid cfg"));
    }

    #[test]
    fn matches_target_tables() {
        let linux = Platform::from_triple("x86_64-unknown-linux-gnu").expect("known triple");

        assert!(linux.applies("cfg(unix)").expect("valid cfg"));
        assert!(linux.applies("x86_64-unknown-linux-gnu").expect("triple"));
        assert!(!linux.applies("x86_64-pc-windows-msvc").expect("triple"));
    }

    #[test]
    fn rejects_unknown_triples() {
        assert!(Platform::from_triple("not-a-triple").is_err());
    }

    #[test]
    fn rejects_invalid_cfg() {
        let linux = Platform::from_triple("x86_64-unknown-linux-gnu").expect("known triple");

        assert!(linux.matches("cfg(not(").is_err());
    }
}
