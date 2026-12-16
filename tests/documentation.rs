//! Keeps the documentation complete and its references correct. See `DOCUMENTING.md`.

use std::fs;
use std::path::{Path, PathBuf};

use cucumber::gherkin::{Feature, GherkinEnv};

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn features() -> PathBuf {
    root().join("tests/features")
}

/// Paths of all feature files, relative to the directory they are in.
fn feature_files() -> Vec<String> {
    let mut files = Vec::new();
    for chapter in fs::read_dir(features()).unwrap() {
        let chapter = chapter.unwrap();
        let name = chapter.file_name().into_string().unwrap();
        if !chapter.file_type().unwrap().is_dir() {
            assert!(!name.ends_with(".feature"), "{name} isn't in a chapter");
            continue;
        }
        for file in fs::read_dir(chapter.path()).unwrap() {
            let file = file.unwrap().file_name().into_string().unwrap();
            files.push(format!("{name}/{file}"));
        }
    }
    assert!(!files.is_empty());
    files
}

#[test]
fn every_feature_file_is_in_the_index() {
    let index = fs::read_to_string(features().join("README.md")).unwrap();
    for file in feature_files() {
        assert!(
            index.contains(&format!("({file})")),
            "{file} isn't in the index"
        );
    }
}

#[test]
fn every_feature_and_rule_is_explained() {
    for file in feature_files() {
        let feature = Feature::parse_path(features().join(&file), GherkinEnv::default()).unwrap();
        assert!(feature.description.is_some(), "{file} has no introduction");
        assert!(
            feature.scenarios.is_empty(),
            "{file} has scenarios outside of rules"
        );
        for rule in feature.rules {
            assert!(
                rule.description.is_some(),
                "\"{}\" in {file} has no text",
                rule.name
            );
        }
    }
}

#[test]
fn references_lead_somewhere() {
    let mut checked = 0;
    let documents = ["README.md", "DOCUMENTING.md", "CLAUDE.md", "PLAN.md"]
        .map(|name| root().join(name))
        .into_iter()
        .chain([features().join("README.md")])
        .chain(
            feature_files()
                .into_iter()
                .map(|file| features().join(file)),
        );
    for document in documents {
        let text = fs::read_to_string(&document).unwrap();
        let name = document.display();
        for reference in code(&text).into_iter().chain(links(&text)) {
            let (file, test) = match reference.split_once("::") {
                Some((file, test)) => (file, Some(test)),
                None => (reference, None),
            };
            let is_file = [".feature", ".md", ".rs"]
                .iter()
                .any(|extension| file.ends_with(extension));
            if !is_file || file.contains([' ', '*']) {
                continue;
            }
            checked += 1;
            let found = [root(), &features(), document.parent().unwrap()]
                .iter()
                .map(|directory| directory.join(file))
                .find(|path| path.is_file())
                .unwrap_or_else(|| panic!("{name} refers to {file}, which doesn't exist"));
            if let Some(test) = test {
                let source = fs::read_to_string(found).unwrap();
                assert!(
                    source.contains(&format!("fn {test}(")),
                    "{name} refers to {reference}, which doesn't exist"
                );
            }
        }
    }
    assert!(checked > 0);
}

/// What is written in backticks, leaving out code blocks.
fn code(text: &str) -> Vec<&str> {
    text.split("```")
        .step_by(2)
        .flat_map(|prose| prose.split('`').skip(1).step_by(2))
        .collect()
}

/// The targets of Markdown links.
fn links(text: &str) -> Vec<&str> {
    text.split("](")
        .skip(1)
        .filter_map(|rest| rest.split_once(')'))
        .map(|(target, _)| target)
        .collect()
}
