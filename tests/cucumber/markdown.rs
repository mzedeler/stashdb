//! Reads feature files that are written in Markdown.
//!
//! The format is like Cucumber's "Markdown with Gherkin", which the parser we use doesn't
//! know. Files are translated to ordinary Gherkin, line by line, so that line numbers in
//! error messages are right. `DOCUMENTING.md` describes the format.

use std::path::Path;

const STEPS: [&str; 5] = ["Given ", "When ", "Then ", "And ", "But "];

#[derive(Clone, Copy, PartialEq)]
enum Part {
    /// Text for the reader.
    Text,
    Steps,
    Examples,
}

pub fn to_gherkin(markdown: &str) -> Result<String, String> {
    let mut output = String::new();
    let mut part = Part::Text;
    let mut in_code = false;
    let mut in_docstring = false;
    // Whether the scenario has got to its steps. Text has to come before them, because a step
    // that was written wrongly would otherwise be taken for text, and silently left out.
    let mut has_steps = false;
    let mut is_new_paragraph = true;

    for (number, line) in markdown.lines().enumerate() {
        let fail = |problem: &str| Err(format!("line {}: {problem}: {line}", number + 1));
        let trimmed = line.trim();
        let is_indented = line.starts_with("  ");

        if trimmed.starts_with("```") {
            if has_steps && !is_indented {
                return fail("code that belongs to a step must be indented");
            }
            if in_docstring || (!in_code && part == Part::Steps && is_indented) {
                in_docstring = !in_docstring;
                output.push_str("\"\"\"");
            } else {
                in_code = !in_code;
            }
        } else if in_docstring {
            output.push_str(line);
        } else if in_code {
            // An example for the reader.
        } else if let Some(heading) = trimmed.strip_prefix('#') {
            let heading = heading.trim_start_matches('#').trim();
            has_steps = false;
            let keyword = heading.split_once(':').map_or("", |(keyword, _)| keyword);
            part = match keyword {
                "Background" | "Scenario" | "Scenario Outline" => Part::Steps,
                "Examples" => Part::Examples,
                _ => Part::Text,
            };
            // Any other heading is for the reader.
            if part != Part::Text || matches!(keyword, "Feature" | "Rule") {
                output.push_str(heading);
            }
        } else if let Some(step) = trimmed.strip_prefix("* ") {
            if part != Part::Steps {
                return fail("a step outside of a scenario (use \"-\" for lists)");
            }
            if !STEPS.iter().any(|keyword| step.starts_with(keyword)) {
                return fail("this isn't a step (use \"-\" for lists)");
            }
            has_steps = true;
            output.push_str(&plain(step));
        } else if trimmed.starts_with('|')
            && (part == Part::Examples || (part == Part::Steps && is_indented))
        {
            let is_separator = trimmed.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
                && trimmed.contains("---");
            if !is_separator {
                output.push_str(&unescape(trimmed));
            }
        } else if let Some(tag) = trimmed
            .strip_prefix("`@")
            .and_then(|tag| tag.strip_suffix('`'))
        {
            output.push('@');
            output.push_str(tag);
        } else if has_steps && !trimmed.is_empty() {
            return fail("only steps can follow a step (they begin with \"*\")");
        } else if part == Part::Steps
            && is_new_paragraph
            && STEPS.iter().any(|keyword| trimmed.starts_with(keyword))
        {
            return fail("this looks like a step, but doesn't begin with \"*\"");
        }
        is_new_paragraph = trimmed.is_empty();
        output.push('\n');
    }
    if in_code || in_docstring {
        return Err("a code block doesn't end".to_owned());
    }
    Ok(output)
}

/// A step without Markdown: values are quoted instead of written as code, and placeholders
/// aren't escaped.
fn plain(step: &str) -> String {
    unescape(&step.replace('`', "\""))
}

/// Without backslashes, "<name>" would be a tag to a Markdown viewer, and disappear.
fn unescape(text: &str) -> String {
    text.replace("\\<", "<").replace("\\>", ">")
}

/// Paths of all feature files below a directory, in order.
pub fn feature_files(directory: &Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(feature_files(&path));
        } else if path.to_str().unwrap().ends_with(".feature.md") {
            files.push(path);
        }
    }
    files.sort();
    files
}
