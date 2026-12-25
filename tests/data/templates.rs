//! Official templates share one naming form, so a new one cannot drift from it unnoticed.

/// Lowercase ASCII words of letters and digits joined by single hyphens.
fn is_slug(name: &str) -> bool {
    name.split('-').all(|word| {
        !word.is_empty()
            && word
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
    })
}

#[test]
fn every_official_template_is_named_by_its_slug() {
    for accepted in ["agent-memory", "general-notes", "knowledge-base-v2"] {
        assert!(is_slug(accepted), "{accepted}");
    }
    for refused in [
        "AgentMemory",
        "agent_memory",
        "agent--memory",
        "-agent-memory",
        "",
    ] {
        assert!(!is_slug(refused), "{refused}");
    }

    let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/templates");
    let mut checked = 0;
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        let template: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let name = template["name"].as_str().unwrap();
        assert!(is_slug(name), "{name} is not a lowercase hyphen slug");
        assert_eq!(path.file_name().unwrap(), format!("{name}.json").as_str());
        checked += 1;
    }
    assert!(checked > 0, "no official templates were found");
}
