# Project scope

Here's what we care about, in order of priority.

- Extreme memory efficiency, <100 MB RSS per engine when idle for any realistic project.
- Fast indexing and ~instant startup with an existing index. Launching an IDE after
  you booted your PC shouldn't make you wait a minute or two with CPU going brrr. Initial
  indexing should be in the same ballpark as rust-analyzer, or better.
- Maintainability. I prefer stupid (in a good way) code even if it makes it more
  verbose. It is important that I know the whole codebase and can orient myself there.
- Convenience for day-to-day work on Rust projects.

## What goes into Rust Glancer?

**No unneeded features**. If something is added, it means that it affects a significant
chunk of users. "Good to have because why not" features are not really for this project.

We prioritize stable Rust. Nightly-only features, especially the ones that change
often, can take quite a bit of time to keep up with.
