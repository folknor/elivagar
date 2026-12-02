//! Brokkr's vendored config fixtures, at the composition boundary before
//! host selection discards the rest of the composed table.

use super::*;

const FIXTURE_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/devkit-fixtures");

#[test]
fn top_level_key_claims() {
    let mut names = BTreeSet::new();
    for rule in &TOP_LEVEL_KEYS.key {
        let name = &rule.name;
        assert!(names.insert(name), "duplicate key {name}");
        let host = toml::Value::Table(toml::from_str("data = 'host'").expect("host table"));
        assert_eq!(
            is_legacy_host(name, &host),
            rule.claim != Claim::Always,
            "{name}"
        );
        for value in [toml::Value::Boolean(true), toml::Value::Array(vec![host])] {
            assert!(!is_legacy_host(name, &value), "{name}");
        }
        if rule.claim == Claim::HostShaped {
            let programs = toml::Value::Table(
                toml::from_str("[devkit]\ncommand = 'devkit'").expect("program table"),
            );
            assert!(!is_legacy_host(name, &programs), "{name}");
            let extension = toml::Value::Table(
                toml::from_str("[custom_extension]\nsetting = 'opaque'").expect("extension table"),
            );
            assert!(is_legacy_host(name, &extension), "{name}");
        }
    }
}

#[derive(serde::Deserialize)]
struct Cases {
    case: Vec<Case>,
}

#[derive(serde::Deserialize)]
struct Case {
    name: String,
    root: Option<PathBuf>,
    files: std::collections::BTreeMap<PathBuf, String>,
    user: Option<String>,
    expected: Expected,
}

#[derive(serde::Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum Expected {
    Composed { composed: String },
    Refused { refusal: String },
}

#[test]
fn brokkr_composition() {
    let cases: Cases = toml::from_str(include_str!(
        "../tests/fixtures/brokkr-host/composition.toml"
    ))
    .expect("composition fixture");
    for case in cases.case {
        let dir = Path::new(FIXTURE_ROOT).join(&case.name);
        if dir.exists() {
            std::fs::remove_dir_all(&dir).expect("clear fixture directory");
        }
        for (path, content) in case.files {
            let path = dir.join("project").join(path);
            std::fs::create_dir_all(path.parent().expect("fixture parent"))
                .expect("fixture directory");
            std::fs::write(path, content).expect("fixture file");
        }
        let project = dir
            .join("project")
            .join(case.root.unwrap_or_else(|| "brokkr.toml".into()));
        let result = match case.user {
            Some(user) => {
                let path = dir.join("user.toml");
                std::fs::write(&path, user).expect("user fixture file");
                compose_with_fixture_user(&project, &path)
            }
            None => {
                let mut table = toml::Table::new();
                compose_project(&project, &mut table).map(|()| table)
            }
        };
        let name = case.name;
        match case.expected {
            Expected::Composed { composed } => {
                let expected: toml::Table = toml::from_str(&composed).expect("expected table");
                assert_eq!(
                    result.unwrap_or_else(|error| panic!("{name}: {error}")),
                    expected,
                    "{name}"
                );
            }
            Expected::Refused { refusal } => {
                let marker = match refusal.as_str() {
                    "cycle" => "include cycle",
                    "included_twice" => "included more than once",
                    "project_in_include" => "'project' is only allowed in the root config",
                    "missing" => "absent.toml",
                    "include_shape" => "'include'",
                    "results_server_in_project" => {
                        "'results_server' belongs to the user-wide config"
                    }
                    "user_key" => "is not allowed in the user-wide config",
                    other => panic!("{name}: unknown refusal {other}"),
                };
                let error = result.expect_err(&name);
                assert!(
                    matches!(&error, DevError::Config(message) if message.contains(marker)),
                    "{name}: {error}"
                );
            }
        }
    }
}

// The user layer is only needed by the fixture harness. Start the project
// fold with it, then remove orphaned user presets as brokkr does for linting.
fn compose_with_fixture_user(project: &Path, user: &Path) -> Result<toml::Table, DevError> {
    let at = |message: &dyn std::fmt::Display| config(format!("{}: {message}", user.display()));
    let text = std::fs::read_to_string(user).map_err(|error| at(&error))?;
    let mut table: toml::Table = toml::from_str(&text).map_err(|error| at(&error))?;
    for key in table.keys() {
        if !TOP_LEVEL_KEYS.user_keys.contains(key) {
            return Err(config(format!(
                "'{key}' is not allowed in the user-wide config"
            )));
        }
    }
    table.retain(|key, _| claim(key) != Some(Claim::UserOnly));

    let mut project_only = toml::Table::new();
    compose_project(project, &mut project_only)?;
    compose_project(project, &mut table)?;
    let mut referenced = BTreeSet::new();
    if let Some(rules) = table.get("textlint").and_then(toml::Value::as_array) {
        for rule in rules {
            match rule.get("preset") {
                Some(toml::Value::String(name)) => {
                    referenced.insert(name.clone());
                }
                Some(toml::Value::Array(names)) => {
                    referenced.extend(
                        names
                            .iter()
                            .filter_map(toml::Value::as_str)
                            .map(str::to_owned),
                    );
                }
                _ => {}
            }
        }
    }
    let project_presets = project_only
        .get("textlint_preset")
        .and_then(toml::Value::as_table);
    if let Some(toml::Value::Table(presets)) = table.get_mut("textlint_preset") {
        // Scalar entries stay in the composed config for brokkr's validation.
        presets.retain(|name, value| {
            !value.is_table()
                || referenced.contains(name)
                || project_presets.is_some_and(|p| p.contains_key(name))
        });
        if presets.is_empty() {
            table.remove("textlint_preset");
        }
    }
    Ok(table)
}

#[test]
fn user_preset_pruning_preserves_scalar_entries() {
    let dir = Path::new(FIXTURE_ROOT).join("local-user-preset-pruning");
    std::fs::create_dir_all(&dir).expect("fixture directory");
    let user = dir.join("user.toml");
    let project = dir.join("brokkr.toml");
    std::fs::write(
        &user,
        "[textlint_preset]\ninvalid = true\nunused = {}\nreplaced = {}\n",
    )
    .expect("user fixture");
    std::fs::write(&project, "[textlint_preset]\nreplaced = false\n").expect("project fixture");
    let expected = toml::from_str("[textlint_preset]\ninvalid = true\nreplaced = false\n")
        .expect("expected table");
    assert_eq!(
        compose_with_fixture_user(&project, &user).expect("composed config"),
        expected
    );

    std::fs::write(&user, "").expect("empty user fixture");
    std::fs::write(&project, "[textlint_preset]\n").expect("empty preset table fixture");
    assert!(
        compose_with_fixture_user(&project, &user)
            .expect("composed config")
            .is_empty()
    );
}
