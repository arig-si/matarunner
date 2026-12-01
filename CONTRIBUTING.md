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

## Sign off the pull request

Pull requests are squash-merged, and the pull request description becomes the commit message on `main`. End the description with the `Signed-off-by` lines of the pull request's commits, one line per person, so the commit on `main` keeps every sign-off.

The `dco` check must pass before a pull request can merge. It checks that every commit is signed off by its author and that the description carries each of those `Signed-off-by` lines. When a line is missing, the check's log lists the lines to add. Editing the description runs the check again.
