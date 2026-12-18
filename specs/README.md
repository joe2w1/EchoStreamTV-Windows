# Shared test vectors

The EchoStreamTV apps (Android, Roku, Samsung and this Windows app) share no code, so rules that
must behave the same everywhere are written down as JSON cases: an input and the expected output.
These files are copies of the ones in the EchoStreamTV repository's `specs/` folder (taken from
its commit `da1f2da`, 2026-12-03). Every value in them is made up.

The Rust unit tests read them from here:

| File | Rule | Test |
|---|---|---|
| `backup_login_filter.json` | Backup values that look like a login are never written or read | `parsers::backup` |
| `backup_v2_cases.json` | Universal backup: source keys and channel references | `parsers::backup` |
| `catchup_urls.json` | Catch-up URLs: templates, types and Xtream archives | `parsers::catchup` |
| `edit_session.json` | Remote editing: the session code and the keys derived from it | `relay::remote_edit` |
| `remote_edit_ops.json` | Remote editing: change lists, their summary and which need the PIN | `relay::remote_edit` |
| `parental_pin.json` | Parental PIN: length, tries and lockout | `security::parental` |

When a file changes in the EchoStreamTV repository, copy it here and run `cargo test`. A case
this app fails shows real drift between the apps: fix the app, don't drop the case.
