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
    /// Alternate `-Z codegen-backend=<name>`; `None` keeps the default LLVM
    /// backend.
    pub(crate) codegen_backend: Option<String>,
}

impl ProfileSettings {
    /// Applies the single-core preset on top of the resolved profile: one
    /// codegen unit (rustc would otherwise spread codegen over every core),
    /// no LTO (its link stage is single-threaded and dominates a one-core
    /// release build), and no incremental compilation state.
    pub(crate) fn apply_single_core_preset(&mut self) {
        self.codegen_units = Some(1);
        self.lto = Some("off".to_owned());
        self.incremental = false;
    }

    /// Selects an alternate codegen backend. Alternate backends do not
    /// support LTO, so LTO is disabled; the backend name is part of the
    /// fingerprint so its artifacts never mix with LLVM ones.
    pub(crate) fn apply_codegen_backend(&mut self, backend: &str) {
        if backend == "llvm" {
            self.codegen_backend = None;
            return;
        }
        self.lto = None;
        self.codegen_backend = Some(backend.to_owned());
    }

    /// Resolves effective settings for `crate_type` under `profile`, applying
    /// manifest `[profile.<name>]` overrides and Cargo-style `build-override`
    /// defaults for build scripts, proc-macros and everything they depend on.
    ///
    /// `in_build_graph` must be true for packages reachable from a build
    /// script or a proc-macro; Cargo builds that whole subgraph with the
    /// `build-override` profile.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn resolve(
        profile: Profile,
        crate_type: CrateType,
        profiles: &BTreeMap<String, ManifestProfile>,
        in_build_graph: bool,
        package_name: &str,
        package_version: &str,
        is_member: bool,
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
                codegen_backend: None,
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
                codegen_backend: None,
            },
            (Profile::Release, false) => Self {
                opt_level: "3".to_owned(),
                debuginfo: "0".to_owned(),
                codegen_units: None,
                lto: None,
                incremental: false,
                codegen_backend: None,
            },
        };

        let table_name = match profile {
            Profile::Debug => "dev",
            Profile::Release => "release",
        };
        if let Some(table) = profiles.get(table_name) {
            // Cargo precedence, first match wins: a named package override,
            // `package."*"` for non-workspace packages, `build-override` for
            // build scripts / proc macros and their dependencies, then the
            // profile table itself.
            if let Some(chosen) = package_override(table, package_name, package_version, is_member)
            {
                if is_build_override {
                    if let Some(nested) = chosen
                        .get("build-override")
                        .and_then(toml_value::Value::as_table)
                    {
                        settings.apply_table(nested);
                    } else {
                        settings.apply_table(chosen);
                    }
                } else {
                    settings.apply_settings(&table.settings);
                    settings.apply_table(chosen);
                }
            } else if is_build_override {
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
        if let Some(value) = map.get("opt-level")
            && let Some(rendered) = format_opt_level(value)
        {
            self.opt_level = rendered;
        }
        if let Some(value) = map.get("debug")
            && let Some(rendered) = format_debuginfo(value)
        {
            self.debuginfo = rendered;
        }
        if let Some(value) = map
            .get("codegen-units")
            .and_then(toml_value::Value::as_integer)
            && let Ok(units) = u64::try_from(value)
        {
            self.codegen_units = Some(units);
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
        let mut rendered = format!(
            "opt={}|dbg={}|cgu={:?}|lto={:?}|inc={}",
            self.opt_level, self.debuginfo, self.codegen_units, self.lto, self.incremental
        );
        // Appended only for alternate backends so the default fingerprint of
        // every existing unit stays byte-identical.
        if let Some(backend) = &self.codegen_backend {
            rendered.push_str("|backend=");
            rendered.push_str(backend);
        }
        rendered
    }
}

/// Finds the `[profile.<name>.package.*]` override table that applies to a
/// package: an exact spec match first, then `"*"` for non-member packages.
fn package_override<'a>(
    table: &'a ManifestProfile,
    package_name: &str,
    package_version: &str,
    is_member: bool,
) -> Option<&'a toml_value::map::Map<String, toml_value::Value>> {
    let packages = table
        .settings
        .get("package")
        .and_then(toml_value::Value::as_table)?;
    for (spec, value) in packages {
        if spec != "*"
            && package_spec_matches(spec, package_name, package_version)
            && let Some(settings) = value.as_table()
        {
            return Some(settings);
        }
    }
    if is_member {
        return None;
    }
    packages.get("*").and_then(toml_value::Value::as_table)
}

/// Matches a Cargo package id spec: `name`, `name:version` or `name@version`.
fn package_spec_matches(spec: &str, name: &str, version: &str) -> bool {
    match spec.split_once([':', '@']) {
        Some((spec_name, spec_version)) => spec_name == name && spec_version == version,
        None => spec == name,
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
    fn applies_single_core_preset_and_backend() {
        let mut settings = ProfileSettings::resolve(
            Profile::Release,
            CrateType::Lib,
            &BTreeMap::new(),
            false,
            "lib",
            "1.0.0",
            true,
        );
        let default_fp = settings.fingerprint_string();
        assert!(!default_fp.contains("backend"));

        settings.apply_codegen_backend("cranelift");
        assert_eq!(settings.codegen_backend.as_deref(), Some("cranelift"));
        assert!(settings.fingerprint_string().contains("|backend=cranelift"));

        settings.apply_single_core_preset();
        assert_eq!(settings.codegen_units, Some(1));
        assert_eq!(settings.lto.as_deref(), Some("off"));
        assert!(!settings.incremental);

        // Backend selection clears LTO so the preset must be applied after it
        // to keep LTO off; here LTO is already off either way.
        settings.apply_codegen_backend("cranelift");
        assert_eq!(settings.lto, None);
        settings.apply_codegen_backend("llvm");
        assert_eq!(settings.codegen_backend, None);
    }

    #[test]
    fn uses_build_override_defaults_for_release_build_scripts() {
        let profiles = BTreeMap::new();
        let lib = ProfileSettings::resolve(
            Profile::Release,
            CrateType::Lib,
            &profiles,
            false,
            "lib",
            "1.0.0",
            true,
        );
        let script = ProfileSettings::resolve(
            Profile::Release,
            CrateType::BuildScript,
            &profiles,
            false,
            "lib",
            "1.0.0",
            true,
        );
        let mac = ProfileSettings::resolve(
            Profile::Release,
            CrateType::ProcMacro,
            &profiles,
            false,
            "lib",
            "1.0.0",
            true,
        );

        assert_eq!(lib.opt_level, "3");
        assert_eq!(script.opt_level, "0");
        assert_eq!(script.debuginfo, "0");
        assert_eq!(mac.opt_level, "0");
        assert!(!lib.incremental);
    }

    #[test]
    fn applies_build_override_to_the_build_graph() {
        let profiles = BTreeMap::new();
        let dep = ProfileSettings::resolve(
            Profile::Debug,
            CrateType::Lib,
            &profiles,
            true,
            "lib",
            "1.0.0",
            true,
        );
        let normal = ProfileSettings::resolve(
            Profile::Debug,
            CrateType::Lib,
            &profiles,
            false,
            "lib",
            "1.0.0",
            true,
        );

        assert_eq!(dep.debuginfo, "0");
        assert!(!dep.incremental);
        assert_eq!(normal.debuginfo, "2");
        assert!(normal.incremental);
    }

    #[test]
    fn enables_incremental_only_for_regular_debug_units() {
        let profiles = BTreeMap::new();
        assert!(
            ProfileSettings::resolve(
                Profile::Debug,
                CrateType::Bin,
                &profiles,
                false,
                "bin",
                "1.0.0",
                true
            )
            .incremental
        );
        assert!(
            !ProfileSettings::resolve(
                Profile::Debug,
                CrateType::BuildScript,
                &profiles,
                false,
                "bin",
                "1.0.0",
                true
            )
            .incremental
        );
    }

    fn table(
        entries: &[(&str, openbuild_manifest::toml_value::Value)],
    ) -> openbuild_manifest::toml_value::Value {
        let mut map = openbuild_manifest::toml_value::map::Map::new();
        for (key, value) in entries {
            map.insert((*key).to_owned(), value.clone());
        }
        openbuild_manifest::toml_value::Value::Table(map)
    }

    #[test]
    fn applies_package_profile_overrides_with_cargo_precedence() {
        use openbuild_manifest::toml_value::Value;
        let packages = table(&[
            (
                "opentaskbar-app",
                table(&[("codegen-units", Value::Integer(16))]),
            ),
            ("sha2", table(&[("opt-level", Value::Integer(3))])),
            ("*", table(&[("opt-level", Value::Integer(2))])),
        ]);
        let release = ManifestProfile {
            name: "release".to_owned(),
            settings: BTreeMap::from([
                ("opt-level".to_owned(), Value::String("z".to_owned())),
                ("codegen-units".to_owned(), Value::Integer(1)),
                ("package".to_owned(), packages),
            ]),
        };
        let profiles = BTreeMap::from([("release".to_owned(), release)]);

        // Named override applies to a workspace member.
        let app = ProfileSettings::resolve(
            Profile::Release,
            CrateType::Lib,
            &profiles,
            false,
            "opentaskbar-app",
            "0.3.8-stable",
            true,
        );
        assert_eq!(app.codegen_units, Some(16));
        assert_eq!(app.opt_level, "z");

        // Named override applies to a registry dependency too.
        let sha2 = ProfileSettings::resolve(
            Profile::Release,
            CrateType::Lib,
            &profiles,
            false,
            "sha2",
            "0.10.0",
            false,
        );
        assert_eq!(sha2.opt_level, "3");

        // `*` applies to non-members only.
        let other_member = ProfileSettings::resolve(
            Profile::Release,
            CrateType::Lib,
            &profiles,
            false,
            "opentaskbar-core",
            "0.3.8-stable",
            true,
        );
        assert_eq!(other_member.opt_level, "z");
        let dep = ProfileSettings::resolve(
            Profile::Release,
            CrateType::Lib,
            &profiles,
            true,
            "serde",
            "1.0.0",
            false,
        );
        assert_eq!(dep.opt_level, "2");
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

        let resolved = ProfileSettings::resolve(
            Profile::Release,
            CrateType::Bin,
            &profiles,
            false,
            "bin",
            "1.0.0",
            true,
        );
        assert_eq!(resolved.opt_level, "s");
        assert_eq!(resolved.debuginfo, "2");
        assert_eq!(resolved.lto.as_deref(), Some("fat"));
    }
}
