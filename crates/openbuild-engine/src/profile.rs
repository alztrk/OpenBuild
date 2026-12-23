//! Effective compiler settings resolved from a build profile and manifest overrides.

use std::collections::BTreeMap;

use openbuild_manifest::{Profile as ManifestProfile, toml_value};

use crate::{CrateType, Profile};

/// Resolved `rustc` optimization and codegen settings for one unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProfileSettings {
    /// `-C opt-level=<value>`.
    pub(crate) opt_level: String,
    /// `-C debuginfo=<value>`.
    pub(crate) debuginfo: String,
    /// Optional `-C codegen-units=<n>`.
    pub(crate) codegen_units: Option<u64>,
    /// Optional `-C lto=<value>`.
    pub(crate) lto: Option<String>,
    /// Whether `-C incremental=<dir>` should be enabled for workspace members.
    pub(crate) incremental: bool,
}

impl ProfileSettings {
    /// Resolves effective settings for `crate_type` under `profile`, applying
    /// manifest `[profile.<name>]` overrides and Cargo-style `build-override`
    /// defaults for build scripts, proc-macros and everything they depend on.
    ///
    /// `in_build_graph` must be true for packages reachable from a build
    /// script or a proc-macro; Cargo builds that whole subgraph with the
    /// `build-override` profile.
    pub(crate) fn resolve(
        profile: Profile,
        crate_type: CrateType,
        profiles: &BTreeMap<String, ManifestProfile>,
        in_build_graph: bool,
    ) -> Self {
        let is_build_override =
            in_build_graph || matches!(crate_type, CrateType::BuildScript | CrateType::ProcMacro);

        let mut settings = match (profile, is_build_override) {
            (Profile::Debug, false) => Self {
                opt_level: "0".to_owned(),
                debuginfo: "2".to_owned(),
                codegen_units: None,
                lto: None,
                incremental: true,
            },
            (Profile::Debug | Profile::Release, true) => Self {
                // Match Cargo's build-override default so build scripts and
                // proc-macros compile fast instead of paying for opt-level=3
                // or full debuginfo.
                opt_level: "0".to_owned(),
                debuginfo: "0".to_owned(),
                codegen_units: None,
                lto: None,
                incremental: false,
            },
            (Profile::Release, false) => Self {
                opt_level: "3".to_owned(),
                debuginfo: "0".to_owned(),
                codegen_units: None,
                lto: None,
                incremental: false,
            },
        };

        let table_name = match profile {
            Profile::Debug => "dev",
            Profile::Release => "release",
        };

        if let Some(table) = profiles.get(table_name) {
            if is_build_override {
                if let Some(override_table) = table
                    .settings
                    .get("build-override")
                    .and_then(toml_value::Value::as_table)
                {
                    settings.apply_table(override_table);
                }
            } else {
                settings.apply_settings(&table.settings);
            }
        }

        settings
    }

    fn apply_settings(&mut self, map: &BTreeMap<String, toml_value::Value>) {
        if let Some(value) = map.get("opt-level") {
            if let Some(rendered) = format_opt_level(value) {
                self.opt_level = rendered;
            }
        }
        if let Some(value) = map.get("debug") {
            if let Some(rendered) = format_debuginfo(value) {
                self.debuginfo = rendered;
            }
        }
        if let Some(value) = map
            .get("codegen-units")
            .and_then(toml_value::Value::as_integer)
        {
            if let Ok(units) = u64::try_from(value) {
                self.codegen_units = Some(units);
            }
        }
        if let Some(value) = map.get("lto") {
            self.lto = format_lto(value);
        }
        if let Some(value) = map.get("incremental").and_then(toml_value::Value::as_bool) {
            self.incremental = value;
        }
    }

    fn apply_table(&mut self, table: &toml_value::map::Map<String, toml_value::Value>) {
        let map: BTreeMap<String, toml_value::Value> = table
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        self.apply_settings(&map);
    }

    /// Stable representation included in unit hashes.
    pub(crate) fn fingerprint_string(&self) -> String {
        format!(
            "opt={}|dbg={}|cgu={:?}|lto={:?}|inc={}",
            self.opt_level, self.debuginfo, self.codegen_units, self.lto, self.incremental
        )
    }
}

fn format_opt_level(value: &toml_value::Value) -> Option<String> {
    if let Some(level) = value.as_integer() {
        return Some(level.to_string());
    }
    value.as_str().map(ToOwned::to_owned)
}

fn format_debuginfo(value: &toml_value::Value) -> Option<String> {
    if let Some(enabled) = value.as_bool() {
        return Some(if enabled { "2" } else { "0" }.to_owned());
    }
    if let Some(level) = value.as_integer() {
        return Some(level.to_string());
    }
    value.as_str().map(ToOwned::to_owned)
}

fn format_lto(value: &toml_value::Value) -> Option<String> {
    if let Some(enabled) = value.as_bool() {
        return Some(if enabled { "fat" } else { "off" }.to_owned());
    }
    value.as_str().map(ToOwned::to_owned)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use openbuild_manifest::Profile as ManifestProfile;

    use super::ProfileSettings;
    use crate::{CrateType, Profile};

    #[test]
    fn uses_build_override_defaults_for_release_build_scripts() {
        let profiles = BTreeMap::new();
        let lib = ProfileSettings::resolve(Profile::Release, CrateType::Lib, &profiles, false);
        let script =
            ProfileSettings::resolve(Profile::Release, CrateType::BuildScript, &profiles, false);
        let mac =
            ProfileSettings::resolve(Profile::Release, CrateType::ProcMacro, &profiles, false);

        assert_eq!(lib.opt_level, "3");
        assert_eq!(script.opt_level, "0");
        assert_eq!(script.debuginfo, "0");
        assert_eq!(mac.opt_level, "0");
        assert!(!lib.incremental);
    }

    #[test]
    fn applies_build_override_to_the_build_graph() {
        let profiles = BTreeMap::new();
        let dep = ProfileSettings::resolve(Profile::Debug, CrateType::Lib, &profiles, true);
        let normal = ProfileSettings::resolve(Profile::Debug, CrateType::Lib, &profiles, false);

        assert_eq!(dep.debuginfo, "0");
        assert!(!dep.incremental);
        assert_eq!(normal.debuginfo, "2");
        assert!(normal.incremental);
    }

    #[test]
    fn enables_incremental_only_for_regular_debug_units() {
        let profiles = BTreeMap::new();
        assert!(
            ProfileSettings::resolve(Profile::Debug, CrateType::Bin, &profiles, false).incremental
        );
        assert!(
            !ProfileSettings::resolve(Profile::Debug, CrateType::BuildScript, &profiles, false)
                .incremental
        );
    }

    #[test]
    fn applies_manifest_profile_overrides() {
        let mut settings = BTreeMap::new();
        settings.insert(
            "opt-level".to_owned(),
            openbuild_manifest::toml_value::Value::String("s".to_owned()),
        );
        settings.insert(
            "debug".to_owned(),
            openbuild_manifest::toml_value::Value::Boolean(true),
        );
        settings.insert(
            "lto".to_owned(),
            openbuild_manifest::toml_value::Value::Boolean(true),
        );
        let profiles = BTreeMap::from([(
            "release".to_owned(),
            ManifestProfile {
                name: "release".to_owned(),
                settings,
            },
        )]);

        let resolved = ProfileSettings::resolve(Profile::Release, CrateType::Bin, &profiles, false);
        assert_eq!(resolved.opt_level, "s");
        assert_eq!(resolved.debuginfo, "2");
        assert_eq!(resolved.lto.as_deref(), Some("fat"));
    }
}
