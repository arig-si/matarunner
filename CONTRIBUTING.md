# Contributing

Thank you for helping with Matara.

## Licence of contributions

This repository is licensed under the [Apache License 2.0](LICENSE). What you contribute is licensed under the same terms (section 5 of the licence). There is no contributor licence agreement to sign.

## Sign your commits (DCO)

Every commit must carry a `Signed-off-by` line. With it you certify the [Developer Certificate of Origin 1.1](https://developercertificate.org/): that you wrote the change, or otherwise have the right to submit it under this repository's licence.

Add the line with `-s`:

```sh
git commit -s -m "Describe the change"
```

It uses the name and email of your git configuration and looks like this:

```
Signed-off-by: Ada Lovelace <ada@example.com>
```

Use your real name. To sign off commits you already made, run `git commit --amend -s` for the last one, or `git rebase --signoff main` for a branch.

## Pull requests

Pull requests are squash-merged, with the pull request description as the commit message on `main`. GitHub adds each commit's `Signed-off-by` line to that commit. The required `dco` check fails when a commit is not signed off by its author.

To bring a pull request up to date, merge `main` into it; the check skips merge commits. Don't rebase commits you already pushed.

## Changelog

Add a line for your change under `## [Unreleased]` in [CHANGELOG.md](CHANGELOG.md), in the group that fits (Added, Changed, Deprecated, Removed, Fixed, Security). Write it for Matara's users, and end it with the pull request number. The required `changelog` check fails when a pull request leaves CHANGELOG.md untouched. For a change users won't notice, such as CI or a typo, add the `no changelog` label instead; if you can't label pull requests in this repository, a maintainer will.

At release, the version-bump pull request renames `[Unreleased]` to the version and date, and the release workflow puts that section at the top of the GitHub Release.
