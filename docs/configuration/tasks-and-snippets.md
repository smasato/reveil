# Task files and snippets

As you add tasks, you can split your configuration into `tasks/*.toml` and `snippets/*.md` alongside `config.toml`. See [Configuration](../configuration.md) for precedence rules and editing commands.

## Example

Save the following text to `~/.config/reveil/snippets/read-only.md`.

```markdown
Do not modify the repository. In the summary, list the files you inspected and explain how you reached your conclusions.
```

Include it from `~/.config/reveil/tasks/review.toml` like this:

```toml
[defaults]
repo = "~/src/example"
base_branch = "main"
timeout = "30m"

[prompt]
header = "Report in Japanese."
footer = "{{include read-only}}"

[tasks.docs-review]
description = "Check for differences between the build instructions and configuration"
sources = ["README.md", "mise.toml"]
prompt = "Compare the build instructions in README.md with the tasks in mise.toml."
rrule = "FREQ=WEEKLY;BYDAY=MO"
dtstart = "2026-01-05T09:00:00"
```

## Loading rules

- reveil reads `.toml` files directly under `tasks/` in name order and skips files whose names start with `.`.
- `[defaults]` applies only to tasks in the same file. It overrides `[defaults]` in the main configuration, but settings on individual tasks take precedence.
- `[prompt]` applies only to tasks in the same file. reveil joins `header`, the task's `prompt`, and `footer` with blank lines.
- Put `{{include NAME}}` on its own line in `prompt`, `header`, or `footer`. reveil ignores leading and trailing whitespace and replaces the whole line with the snippet. Names can contain only ASCII letters, digits, `-`, and `_`.
- A missing or empty snippet, a snippet containing another `{{include`, or an inline `{{include` is a configuration error. Snippets cannot be nested.

## Find tasks that use a snippet

Before editing a snippet, check which tasks include it.

```sh
reveil --json config affected --snippet read-only
```

Pass the snippet name without its extension to `config affected`. The output includes disabled tasks. For each task that references the snippet, `source` shows where the task is defined and `parts` shows where the snippet is included (`header`, `body`, or `footer`). To see the expanded prompt and where its values came from, use [`reveil task show TASK --explain`](../configuration.md#trace-inherited-values-and-prompt-assembly).
