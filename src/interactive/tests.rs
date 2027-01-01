use std::os::unix::fs::symlink;

use super::*;
use crate::definition::parse;

fn fixture(cwd: &str, extra: &str) -> Definition {
    parse(format!("+++\nschedule = '0 9 * * *'\ncwd = '{cwd}'\n{extra}\n+++\nSynthetic").as_bytes())
        .unwrap()
}

#[test]
fn resolves_home_relative_paths_to_the_requested_directory() {
    let home = tempfile::tempdir().unwrap();
    let main = home.path().join("checkout/main");
    fs::create_dir_all(&main).unwrap();
    symlink("checkout/main", home.path().join("linked main")).unwrap();
    for cwd in ["~/linked main", "~//linked main"] {
        let definition = fixture(cwd, "space = 'Fixture Space'\nenable = ['none']");
        let checked = preflight(&definition, Some(home.path()), None).unwrap();
        assert_eq!(checked.cwd(), fs::canonicalize(&main).unwrap());
        assert_eq!(checked.space(), "Fixture Space");
        assert!(checked.disable_optional_resources());
    }

    let definition = fixture("~", "");
    let checked = preflight(&definition, Some(home.path()), None).unwrap();
    assert_eq!(checked.cwd(), fs::canonicalize(home.path()).unwrap());
    assert!(!checked.disable_optional_resources());
}

#[test]
fn rejects_unusable_paths_and_space() {
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("file"), "not a directory").unwrap();
    symlink("missing", home.path().join("broken")).unwrap();
    for cwd in ["checkout/main", "~other", "~/file", "~/broken", "~/missing"] {
        let error = preflight(&fixture(cwd, ""), Some(home.path()), None).unwrap_err();
        assert!(error.to_string().starts_with("cwd:"));
    }
    let definition = fixture("~", "");
    assert!(preflight(&definition, None, None).is_err());
    assert!(preflight(&definition, Some(Path::new("relative")), None).is_err());

    for extra in ["space = ' '", r#"space = "bad\nname""#] {
        let error = preflight(&fixture("~", extra), Some(home.path()), None).unwrap_err();
        assert!(error.to_string().starts_with("space:"));
    }
}

#[test]
fn fails_closed_on_unverified_selectors_and_inherited_resource_overrides() {
    let home = tempfile::tempdir().unwrap();
    let slot = fixture("~", "slot = 'named'");
    let error = preflight(&slot, Some(home.path()), None).unwrap_err();
    assert!(error.to_string().starts_with("slot:"));

    for enable in [
        "[]",
        "['web']",
        "['unknown']",
        "['none', 'web']",
        "['none', 'none']",
    ] {
        let definition = fixture("~", &format!("enable = {enable}"));
        let error = preflight(&definition, Some(home.path()), None).unwrap_err();
        assert!(error.to_string().starts_with("enable:"));
    }
    for extra in ["", "enable = ['none']"] {
        let definition = fixture("~", extra);
        for value in ["", "web", "none"] {
            let error =
                preflight(&definition, Some(home.path()), Some(OsStr::new(value))).unwrap_err();
            assert!(error.to_string().contains("PI_ENABLE"));
        }
    }
    assert!(
        preflight(
            &fixture("~", "interactive = false"),
            Some(home.path()),
            None
        )
        .is_err()
    );
}
