# Tylerium.pro statement page

`webserver/statement/index.html` (`/statement/`) is the owner's public response to the claims in Tyler's Tylerium.pro bio. It is static HTML on the shared legal layout (`/legal.css`), with no backend.

## Homepage banner

The signed-in homepage (`webserver/index.html`, styled in `home.css`) shows a one-line notice under the masthead linking to `/statement/`. It is hidden by default and a small inline script shows it. A visitor who presses dismiss, or follows the "Read my response" link, never sees it again in that browser (`localStorage` key `statementBannerDismissed`), and after 2026-12-25 (UTC, `END` in the script) nobody sees it. Dismissal is per browser, not per account. To remove it entirely, delete the `#statement-banner` block and the `.statement-banner*` rules.

**Not otherwise wired up.** The signed-out intro page doesn't link to it, it isn't in `sitemap.xml`, and `/statement` is not in the signed-out exemption list in `handler.rs` (`is_exempt`), so signed-out visitors are redirected. Publishing it widely means adding it to that list, a footer link, and the sitemap.

## Figures

Lines are counted by commit author name; "Tyler Thompson" and "Codex" are counted as Tyler's, and the table also shows Tyler alone.

- **History** (lines ever added): `git log --numstat --format='AUTHOR:%an'`, summing the added column per author. Total 1,121,842; Tyler + Codex 81,760 (7.3%), Tyler alone 66,279 (5.9%).
- **Today** (lines in the tree): `git blame -w -M -C --line-porcelain HEAD -- <file>` over tracked files, counting `author` lines. Lockfiles, images, fonts and similar non-code files are excluded. The total is 634,161; Tyler + Codex is 24,150 (3.8%), Tyler alone 18,028 (2.8%). Last counted 2026-11-30.

Re-run both on a full clone (`git fetch --unshallow` first) and update the page and this doc together if the numbers are refreshed.
