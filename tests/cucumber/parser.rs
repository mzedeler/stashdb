//! Gives our Markdown feature files to Cucumber.

use std::path::{Path, PathBuf};

use cucumber::feature::Ext;
use cucumber::gherkin::{Feature, GherkinEnv};
use cucumber::{Parser, cli, parser};
use futures_util::stream;

use crate::markdown::{feature_files, to_gherkin};

pub struct MarkdownParser;

impl Parser<&'static str> for MarkdownParser {
    type Cli = cli::Empty;
    type Output = stream::Iter<std::vec::IntoIter<parser::Result<Feature>>>;

    fn parse(self, directory: &'static str, _: cli::Empty) -> Self::Output {
        let features: Vec<_> = feature_files(Path::new(directory))
            .into_iter()
            .map(|path| Ok(parse(path).expand_examples()?))
            .collect();
        stream::iter(features)
    }
}

/// A file that can't be read is a mistake that should stop everything.
fn parse(path: PathBuf) -> Feature {
    let name = path.display();
    let markdown = std::fs::read_to_string(&path).unwrap();
    let gherkin = to_gherkin(&markdown).unwrap_or_else(|problem| panic!("{name}: {problem}"));
    let mut feature = Feature::parse(gherkin, GherkinEnv::default())
        .unwrap_or_else(|problem| panic!("{name}: {problem}"));
    feature.path = Some(path);
    feature
}
