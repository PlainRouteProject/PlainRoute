# Splitting a configuration

Start with `plainroute.conf`. Put common values in a named snippet and one site per file in the `sites` directory.

```text
listen 127.0.0.1:${PORT:-8080}
workers auto
reload auto

snippet api_defaults {
    timeout connect 3s
    timeout read 30s
    limit body 8MiB
    preserve_host name
}

include sites/*.conf
```

For example, save this site as `sites/orders.conf`.

```text
site orders.example.test {
    use api_defaults
    proxy http://${ORDERS_HOST:-127.0.0.1}:9000
}
```

Check the whole configuration in the service's environment.

```sh
plainroute check plainroute.conf
plainroute run plainroute.conf
```

## Includes

- `include file` inserts that file at this point. It also works inside a block. Relative **include paths** use the directory of the file that contains the directive. Paths to resources such as certificates, static roots and logs still use the main configuration directory.
- `*` matches zero or more characters in the filename. Matches are sorted by path. Dot files require a pattern beginning with a dot. An unmatched pattern, a directory in the matches, an unreadable file or an include cycle fails the check.
- File order matters for normal directives. Define a pool before any site that uses it. Keep the main file outside its own glob.

## Shared directives

Declare `snippet name {` at the top level and put the closing brace on a separate line. Insert the body with `use name`. Snippets can refer to each other, including forward references. Bodies contain directives, without nested site or pool blocks. Each name has one definition. Repeated settings follow the regular parser's duplicate rules. To customize a shared setting, leave it out of the snippet and set it in each site.

## Environment values

`${NAME}` requires a nonempty variable. `${NAME:-value}` uses the fallback for an absent or empty variable. Values expand once in directive arguments, including inside a token. Directive names must be literal. Use letters, digits and underscores in names, starting with a letter or underscore. A value must be one token and cannot contain whitespace, control characters, braces or a hash sign. There is no shell evaluation.

Use trusted values. Settings can influence paths, listeners, header values and destinations. Keep credentials outside configuration tokens because diagnostics and the corresponding services may expose them. A running process retains the environment it inherited at startup.

## Reload

With `reload auto`, Plainroute periodically expands the full tree. It compares two consecutive snapshots before applying a change. This catches edits in included files plus added and removed glob matches. A failed read or validation keeps the previous configuration serving traffic. Use `plainroute reload plainroute.conf` for an explicit reload, including changes to certificate contents at an unchanged path. Publish related edits together using a prepared directory and a single main-file replacement to avoid an intermediate valid configuration.

Plainroute accepts UTF-8 regular files, up to 1,024 reads totaling 8 MiB. Include and snippet chains each allow 32 levels. Expansion is limited to 100,000 directives and 8 MiB of text. Site aliases and their routes are also checked against a 100,000-entry expansion budget.
