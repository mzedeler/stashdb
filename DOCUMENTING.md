# Documenting stashdb

The files in `tests/features` are both the documentation and the tests. They are written for
somebody who has never seen stashdb, and run against the real server. The index is
`tests/features/README.md`.

## Principles

1. **Every behaviour that a user can see has a scenario.** Change the scenarios together with
   the code. Documentation that isn't tested goes stale.
2. **Only describe what works now.** Plans belong in `PLAN.md` and `BACKLOG.md`. When a missing
   feature may surprise the reader, say so and refer to the backlog.
3. **Explain first, then show.** The text says what a feature is for, how to use it and why it
   works that way. The scenarios show exactly what happens. Don't repeat them in prose.
4. **One subject per file.** Split a file when it answers two different questions. Chapters are
   numbered directories in the order in which a newcomer needs them.
5. **There is one place to start.** `tests/features/1_getting_started/first_steps.feature` is a
   short tour that refers to the chapters. It shows the common case and leaves out details.
6. **Say everything once.** Put it where the reader would look first, and refer to it from other
   places.
7. **Refer to unit tests for what can't be seen over HTTP**, and for long lists of unusual cases.
   Don't copy them into scenarios.

## How a file is built

- `Feature:` is a title like a heading in a manual. Below it comes an introduction: what it is,
  when to use it, and an example with `curl` if that helps.
- `Rule:` is one statement that is always true, such as "Revisions only grow". Below it comes the
  reason, or what to be careful about. Every rule has such a text.
- `Scenario:` is one example of the rule. Its name says what is special about it. Start with the
  most ordinary one. Add a text only if the name isn't enough.
- Steps describe requests and responses, not how the test works. Reuse existing steps from
  `tests/cucumber/steps.rs`.
- Use plain words and short sentences.

## Markdown in feature files

The texts below `Feature`, `Rule` and `Scenario` are Markdown: paragraphs, lists, tables, links
and code blocks. The Gherkin parser sets some limits:

- No headings, and no lines that begin with `#`. They are comments, and disappear. Use a `Rule`
  instead of a heading.
- No lines that begin with `@`, or with the words `Background`, `Rule`, `Example` or `Scenario`.
- In the text of a scenario, no lines that begin with `Given`, `When`, `Then`, `And`, `But` or
  `*`. They are steps. Make lists with `-` everywhere.

## References

Write references in backticks, so that `tests/documentation.rs` can check that they exist:

- another feature file: `4_collections/change_feed.feature`
- a unit test: `src/condition.rs::tags_may_contain_commas`
- any other file: `src/target.rs`

The same test checks that every feature file is in the index, and that every feature and rule
has a text.

## Tags

- `@slow`: takes up to a minute or needs much memory. Left out unless `STASHDB_SLOW=1` is set. CI
  runs these too.
- `@pending`: describes something that isn't implemented yet. Use it only while working on that
  feature, and remove it when the feature is done.
