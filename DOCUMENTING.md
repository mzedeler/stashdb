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
5. **There is one place to start.** `tests/features/1_getting_started/first_steps.feature.md` is
   a short tour that refers to the chapters. It shows the common case and leaves out details.
6. **Say everything once.** Put it where the reader would look first, and refer to it from other
   places.
7. **Refer to unit tests for what can't be seen over HTTP**, and for long lists of unusual cases.
   Don't copy them into scenarios.

## How a file is built

- `# Feature:` is a title like a heading in a manual. Below it comes an introduction: what it
  is, when to use it, and an example with `curl` if that helps.
- `## Rule:` is one statement that is always true, such as "Revisions only grow". Below it comes
  the reason, or what to be careful about. Every rule has such a text.
- `### Scenario:` is one example of the rule. Its name says what is special about it. Start with
  the most ordinary one. Add a text only if the name isn't enough.
- Steps describe requests and responses, not how the test works. Reuse existing steps from
  `tests/cucumber/steps.rs`.
- Use plain words and short sentences.

## The format

Feature files are Markdown, so they can be read on GitHub, and their names end in `.feature.md`.
The format is nearly Cucumber's
[Markdown with Gherkin](https://github.com/cucumber/gherkin/blob/main/MARKDOWN_WITH_GHERKIN.md).
`tests/cucumber/markdown.rs` translates it, because our Cucumber doesn't know it.

````markdown
# Feature: Storing objects

`PUT` stores the body under the path.

## Background:

* Given a running server

## Rule: A path has one object

A second `PUT` replaces the first.

`@slow`

### Scenario Outline: Storing something with a type

* When I PUT `hello` to `/a` with headers:
  | Header       | Value    |
  |--------------|----------|
  | Content-Type | \<type\> |
* Then the status is \<status\>
* And the body is the JSON:
  ```json
  {"a": "/a"}
  ```

#### Examples:

| type       | status |
|------------|--------|
| text/plain | 201    |
````

- **Steps** begin with `*`. Use `-` for all other lists.
- **Values** are written as code. The step definitions see them in double quotes. Write an empty
  value as `""`.
- **Tables and code blocks of a step** are indented by two spaces. The first row of a table is a
  heading, and the step definitions leave it out.
- **Placeholders** are written `\<type\>`, but without backslashes inside of code.
- **Tags** are on a line of their own before the heading, as code.
- Everything else is for the reader. In a scenario, it has to come before the steps.

## References

Use links that work on GitHub. `tests/documentation.rs` checks that they lead somewhere. Write the
name of a unit test as code, so that the test is looked up in the file:

```markdown
See [The change feed](../4_collections/change_feed.feature.md).
See [`tags_may_contain_commas`](../../../src/condition.rs).
```

File names in backticks, like `src/target.rs`, are checked too.

The same tests check that every feature file is in the index, and that every feature and rule has
a text.

## Tags

- `@slow`: takes up to a minute or needs much memory. Left out unless `STASHDB_SLOW=1` is set. CI
  runs these too.
- `@serial`: needs so much memory or disk space that nothing else should run at the same time.
- `@pending`: describes something that isn't implemented yet. Use it only while working on that
  feature, and remove it when the feature is done.
