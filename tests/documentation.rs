//! Keeps the documentation complete and its references correct. See `DOCUMENTING.md`.

use std::fs;
use std::path::{Path, PathBuf};

use cucumber::gherkin::{Feature, GherkinEnv};

#[path = "cucumber/markdown.rs"]
mod markdown;

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn features() -> PathBuf {
    root().join("tests/features")
}

/// Paths of all feature files, relative to the directory they are in.
fn feature_files() -> Vec<String> {
    let files: Vec<_> = markdown::feature_files(&features())
        .iter()
        .map(|path| path.strip_prefix(features()).unwrap())
        .map(|path| path.to_str().unwrap().to_owned())
        .collect();
    assert!(!files.is_empty());
    files
}

/// Cucumber would silently leave out a file with another name.
#[test]
fn there_are_no_other_files() {
    for chapter in fs::read_dir(features()).unwrap() {
        let chapter = chapter.unwrap();
        if chapter.file_type().unwrap().is_dir() {
            for file in fs::read_dir(chapter.path()).unwrap() {
                let name = file.unwrap().file_name().into_string().unwrap();
                assert!(name.ends_with(".feature.md"), "{name} isn't a feature file");
            }
        } else {
            assert_eq!(chapter.file_name(), "README.md", "this isn't in a chapter");
        }
    }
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
        let text = fs::read_to_string(features().join(&file)).unwrap();
        let gherkin = markdown::to_gherkin(&text).unwrap();
        let feature = Feature::parse(gherkin, GherkinEnv::default()).unwrap();
        assert!(
            is_explained(&text, "Feature", &feature.name),
            "{file} has no introduction"
        );
        assert!(
            feature.scenarios.is_empty(),
            "{file} has scenarios outside of rules"
        );
        for rule in feature.rules {
            assert!(
                is_explained(&text, "Rule", &rule.name),
                "\"{}\" in {file} has no text",
                rule.name
            );
        }
    }
}

/// Otherwise a scenario could test less than it seems to.
#[test]
fn mistakes_in_feature_files_are_noticed() {
    let scenario = |steps: &str| {
        markdown::to_gherkin(&format!(
            "# Feature: F\n\n## Rule: R\n\n### Scenario: S\n\n{steps}"
        ))
    };
    assert!(scenario("A text.\n\n* When I GET `/a`\n* Then the body is empty").is_ok());
    for wrong in [
        "When I GET `/a`",
        "* When I GET `/a`\nThen the body is empty",
        "* When I GET `/a`\n\n- Then the body is empty",
        "* I GET `/a`",
        "* When I PUT to `/a` with headers:\n| Header | Value |\n|---|---|\n| A | b |",
        "* Then the body is:\n```json\n{}\n```",
        "* Then the body is:\n  ```json\n  {}",
        "#### Scenaro: T\n\n* When I GET `/a`",
    ] {
        assert!(scenario(wrong).is_err(), "{wrong}");
    }
}

/// Is there a text between this heading and the next one?
fn is_explained(text: &str, keyword: &str, name: &str) -> bool {
    let (_, rest) = text.split_once(&format!("# {keyword}: {name}\n")).unwrap();
    let rest = rest.trim_start();
    !rest.is_empty() && !rest.starts_with('#') && !rest.starts_with("`@")
}

fn documents() -> Vec<PathBuf> {
    let documents = [
        "README.md",
        "DOCUMENTING.md",
        "CLAUDE.md",
        "ARCHITECTURE.md",
        "benches/README.md",
    ];
    documents
        .map(|name| root().join(name))
        .into_iter()
        .chain([features().join("README.md")])
        .chain(markdown::feature_files(&features()))
        .collect()
}

#[test]
fn file_names_in_backticks_exist() {
    let mut checked = 0;
    for document in documents() {
        let text = read_prose(&document);
        for file in code(&text) {
            let is_file = [".md", ".rs"].iter().any(|end| file.ends_with(end));
            if !is_file || file.starts_with('.') || file.contains([' ', '*']) {
                continue;
            }
            checked += 1;
            let exists = [root(), document.parent().unwrap()]
                .iter()
                .any(|directory| directory.join(file).is_file());
            assert!(exists, "{} mentions {file}", document.display());
        }
    }
    assert!(checked > 0);
}

#[test]
fn links_lead_somewhere() {
    let mut checked = 0;
    for document in documents() {
        let text = read_prose(&document);
        for (label, target) in links(&text) {
            if target.starts_with("http") {
                continue;
            }
            checked += 1;
            let problem = format!("{} links to {target}", document.display());
            let (file, anchor) = target.split_once('#').unwrap_or((target, ""));
            let path = match file {
                "" => document.clone(),
                _ => document.parent().unwrap().join(file),
            };
            let content = fs::read_to_string(path).expect(&problem);
            if !anchor.is_empty() {
                let mut headings = content.lines().filter(|line| line.starts_with('#'));
                assert!(headings.any(|line| to_anchor(line) == anchor), "{problem}");
            }
            // A link to a source file that isn't labelled with its name is about a test.
            if let Some(test) = label.strip_prefix('`').and_then(|l| l.strip_suffix('`'))
                && file.ends_with(".rs")
                && !test.ends_with(".rs")
            {
                assert!(
                    content.contains(&format!("fn {test}(")),
                    "{problem}: {test}"
                );
            }
        }
    }
    assert!(checked > 0);
}

/// The name that GitHub gives to a heading.
fn to_anchor(heading: &str) -> String {
    heading
        .trim_start_matches('#')
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
}

/// A document without its code blocks.
fn read_prose(document: &Path) -> String {
    let mut fence: Option<String> = None;
    let mut prose = String::new();
    for line in fs::read_to_string(document).unwrap().lines() {
        let ticks: String = line.trim().chars().take_while(|c| *c == '`').collect();
        match &fence {
            Some(opening) if ticks == *opening => fence = None,
            Some(_) => {}
            None if ticks.len() >= 3 => fence = Some(ticks),
            None => {
                prose.push_str(line);
                prose.push('\n');
            }
        }
    }
    prose
}

/// What is written in backticks.
fn code(prose: &str) -> impl Iterator<Item = &str> {
    prose.split('`').skip(1).step_by(2)
}

/// The labels and targets of Markdown links.
fn links(text: &str) -> Vec<(&str, &str)> {
    let mut links = Vec::new();
    for (position, _) in text.match_indices("](") {
        let label = text[..position].rsplit('[').next().unwrap();
        let (target, _) = text[position + 2..].split_once(')').unwrap();
        links.push((label, target));
    }
    links
}
