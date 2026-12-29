use super::*;
use crate::tool::test_support::TempDir;

#[test]
fn explicit_prefix_loads_bounded_text_without_interpreting_metadata() {
    let dir = TempDir::new("skills");
    let folder = dir.path().join("fixture-skill");
    std::fs::create_dir(&folder).unwrap();
    let file = folder.join("SKILL.md");
    let body = "---\nname: fixture-skill\nmodel: not-a-runtime-override\n---\nReview the requested change.\n";
    std::fs::write(&file, body).unwrap();
    let reserved = dir.path().join("swarm");
    std::fs::create_dir(&reserved).unwrap();
    std::fs::write(reserved.join("SKILL.md"), body).unwrap();
    assert!(load(dir.path(), "swarm").unwrap().is_none());
    let skill = load(dir.path(), "fixture-skill").unwrap().unwrap();
    assert!(skill.text.ends_with(body));
    let message = crate::history::Message::Skill(skill.clone());
    assert!(message.model_text().contains(&format!(
        r#"base="{}""#,
        crate::xml::attr(&folder.to_string_lossy())
    )));
    std::fs::write(&file, "changed").unwrap();
    assert!(skill.text.ends_with(body));
    for text in [
        "Discuss /fixture-skill here",
        " /fixture-skill",
        "/tmp/x has the results",
        "/",
        "//host/path",
        "/../fixture-skill please",
    ] {
        let mut input = crate::agent::Input::from(text.to_owned());
        input.resolve_skill().unwrap();
        assert_eq!(input.text, text);
        assert!(input.skills.is_empty());
    }
    for name in [
        "",
        ".",
        "..",
        "../fixture-skill",
        "fixture-skill/other",
        "fixture-skill/.",
        "fixture-skill//",
        "fixture-skill\\other",
        "fixture-skill\u{1b}",
    ] {
        assert!(load(dir.path(), name).unwrap().is_none(), "{name:?}");
    }
    for bytes in [
        Vec::new(),
        vec![255],
        vec![b'x'; usize::try_from(MAX_BYTES).unwrap() + 1],
    ] {
        std::fs::write(&file, bytes).unwrap();
        assert!(load(dir.path(), "fixture-skill").is_err());
    }
    std::fs::remove_file(&file).unwrap();
    assert!(load(dir.path(), "fixture-skill").unwrap().is_none());
    assert!(load(dir.path(), "unknown").unwrap().is_none());
    std::os::unix::fs::symlink("missing", &file).unwrap();
    assert!(load(dir.path(), "fixture-skill").unwrap().is_none());
    std::fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink("/dev/null", &file).unwrap();
    assert!(load(dir.path(), "fixture-skill").is_err());
}

#[test]
fn file_backed_skills_always_render_base_and_builtin_skills_omit_it() {
    if let Some(root) = crate::history::Skill::root() {
        let dir = root.join("default-root-skill");
        let skill = crate::history::Skill {
            name: "default-root-skill".into(),
            path: dir.join("SKILL.md"),
            text: "Follow the steps.".into(),
        };
        let message = crate::history::Message::Skill(skill);
        assert!(message.model_text().contains(&format!(
            r#"base="{}""#,
            crate::xml::attr(&dir.to_string_lossy())
        )));
    }
    let builtin =
        crate::history::Message::Skill(crate::history::Skill::swarm("Coordinate.".into()));
    assert!(builtin.model_text().starts_with(r#"<skill name="swarm">"#));
}
