# APT repository (apt.mirranet.de)

The `apt` job of the build workflow publishes the Debian packages to the MirraNET APT
repository, a reprepro repository on the server that also holds the signing key. The job copies
the packages there over SSH and runs `publish.sh`, which adds them with `reprepro includedeb`.

| Build | Suite | Package version |
| --- | --- | --- |
| Release tag `vX.Y.Z` (Actions › Release) | `stable` and `dev` | `X.Y.Z-1` |
| Push to `main` | `dev` | `X.Y.Z+dev.<build>.g<commit>-1` |
| Pull request | — | not published |

`dev-version.sh` gives a main build its development version. It sorts after the release it was
built on and before the next release, and later builds sort after earlier ones, so `apt upgrade`
moves a dev install forward in the right order. Each suite keeps one version per package: a new
dev build replaces the previous one.

A release is copied from `stable` to `dev` (`reprepro copy`), so an install that only has the `dev`
suite gets it as well and never falls behind a release. The next main build then replaces it there;
a main build that is already newer than the release stays.

## The dev suite on the server

Until the repository has a `dev` suite, main builds skip publishing with a warning. To add it,
append a block to `conf/distributions` in the repository directory: a copy of the `stable` block
with its own `Codename`, `Label` and `Description`, and the same `SignWith`:

```
Origin: MirraNET
Label: MirraNET dev
Codename: dev
Architectures: amd64 arm64
Components: main
Description: MirraNET development builds (from main, not released)
SignWith: <same key as stable>
```

Then create the suite's index once:

```sh
sudo -u aptdeploy reprepro -b /home/apt export dev
```

## Installing development builds

```sh
sudo install -d /etc/apt/keyrings
sudo curl -fsSL https://apt.mirranet.de/mirranet.gpg -o /etc/apt/keyrings/mirranet.gpg
echo "deb [signed-by=/etc/apt/keyrings/mirranet.gpg] https://apt.mirranet.de dev main" \
    | sudo tee /etc/apt/sources.list.d/mirranet-dev.list
sudo apt update && sudo apt install ondura-server
```

The `dev` suite is enough on its own: it has the latest dev build, until a release overtakes it.
To go back to releases only, remove `mirranet-dev.list` and install the stable version
explicitly (`sudo apt install ondura-server=<version>-1`).
