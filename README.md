# lfs-dal

A custom transfer agent for Git LFS powered by OpenDAL.

> [!IMPORTANT]
> **Google Drive large-object support is a release blocker.** The current pinned OpenDAL 0.47.3 Google Drive writer rejects new objects larger than 8 MiB. This is not a general Git LFS size limit, and other backends are unaffected by this guard. The priority is to migrate to resumable Drive uploads with bounded memory, preserve size and SHA-256 verification, handle failed transfers correctly, and verify a generated multi-chunk Drive upload followed by an independent restore. Until that is verified, do not rely on this build to archive large Drive-backed objects or reclaim their originals.

## Overview

* Git LFS can switch the storage backend by [custom transfer agents][custom-transfer].
* OpenDAL provides access to [many storage systems][services] such as Azure, GCP, AWS S3, WebDAV, Dropbox, Google Drive, One Drive, etc.
* lfs-dal enables you to store LFS data on many storage systems!

## Changes in this fork


- SHA-256 verification of source, uploaded and downloaded content; existing content-addressed objects are rechecked instead of deliberately overwritten.
- Downloads use temporary files and are returned to Git LFS only after size and digest validation. Linked worktrees use their Git common directory for LFS staging.
- Google Drive is explicitly enabled in **local** Git configuration. A committed configuration cannot choose a Drive destination or supply credentials.
- Access tokens are supplied by the invoking process, not written to Git configuration or logged by this fork. Transfer errors do not include raw backend responses.

The changes are backend-independent except for the explicit Google Drive authorization configuration. The fork is based on upstream 0.1.3 (7518ad2), and retains its MIT license.

Build this checkout with `cargo build --release --locked` and test with `cargo test --locked`; published upstream binaries and packages do not necessarily include these changes.

## Installation

To use the reliability fixes in this fork, build the reviewed fork checkout, not an upstream registry or tap package:

```bash
cargo build --release --locked
```

The executable is `target/release/lfs-dal` on macOS/Linux, or `target/release/lfs-dal.exe` on Windows. Configure Git LFS's custom transfer agent with the **absolute path to this exact executable**, as shown under Usage. The checkout and executable can remain outside the repository whose LFS objects you transfer.

For a reproducible installation or restore receipt, record the source commit and SHA-256 of the executable actually configured by Git LFS. For example, use `git rev-parse HEAD` in the fork checkout and your platform's SHA-256 file checksum tool. The displayed package version alone does not establish that the fork's changes are present.

The upstream project also offers `cargo install lfs-dal` and the `regen100/lfs-dal` Homebrew tap. These select upstream packages, which may not contain the fixes described here; use them only if you intentionally want the upstream version.

## Usage

### `git-lfs` configuration

Configure `git-lfs` to use `lfs-dal` as a custom transfer agent.

```bash
$ git lfs install --local
$ git config lfs.standalonetransferagent lfs-dal
$ git config lfs.customtransfer.lfs-dal.path /PATH/TO/LFS-DAL
$ git config -f .lfsconfig lfs.url lfs-dal  # avoid to push to the default server accidentally
```

### `lfs-dal` configuration

Configure OpenDAL service settings in `lfs-dal` section at `.lfsdalconfig` or `.git/config`.
`lfs-dal --list` shows available schemes.
For service-specific options, refer to the [OpenDAL documentation][services].

> \[!NOTE]
> gitconfig does not allow `_` in keys. Use `-` instead.

> \[!NOTE]
> lfs-dal looks for `.lfsdalconfig` and `.git/config`.
> `.git/config` is not committed to the repository.

> \[!CAUTION]
> Do not commit your credentials to the repository.
> Some OpenDAL services support importing credentials via environment variables.

### AWS S3 example

```bash
$ git config -f .lfsdalconfig lfs-dal.scheme s3
$ git config -f .lfsdalconfig lfs-dal.bucket test
$ git config -f .lfsdalconfig lfs-dal.region us-east-1
$ git config lfs-dal.access-key-id 123456
$ git config lfs-dal.secret-access-key 123456
```

### Using AWS SSO credentials

Use [aws2-wrap](https://github.com/linaro-its/aws2-wrap).

```bash
$ aws2-wrap git lfs pull
```

## Google Drive configuration

**Current pinned backend limitation:** OpenDAL 0.47.3 uses a one-shot Google Drive writer. With this fork's 8 MiB transfer chunks, a new Drive object larger than 8 MiB is rejected before creating a writer; it is not buffered into memory or silently treated as successful. Existing objects still require complete checksum verification. Other backends retain their own capabilities. A local-filesystem multi-chunk test does not establish Drive resumability; do not reclaim source data on this evidence. A future OpenDAL upgrade and a separately authorized multi-chunk Drive upload and independent restore are needed before using this path for larger artifacts.


1. Create or select a Google Cloud project owned by your organization or yourself. Enable the **Google Drive API**.
2. In **Google Auth platform**, configure Branding, Audience, and Data Access. Choose the permitted audience and add test users if required by the project's configuration.
3. In **Clients**, create an OAuth 2.0 client ID appropriate to your OAuth provider:
   - **Web application** (the configuration verified by the earlier pilot): register the provider's exact authorized redirect URI. A local development provider can have a fixed localhost callback, including its port and path; hosted providers should use their authorized HTTPS callback.
   - **Desktop app** (alternative for an installed-app provider): use Google's supported loopback callback mechanism, where the provider starts a local listener and supplies its loopback URL and available port. This is not the same as managing a list of fixed Web application redirect URIs. The provider must support the Desktop flow.
   Download the client JSON configuration and keep it privately outside every Git repository.
4. Use your organization's approved OAuth client or a Google-supported OAuth library for the browser-based authorization-code flow matching the client type; request only the `https://www.googleapis.com/auth/drive.file` scope. Use a distinct client identity and storage folder for work versus personal use. Obtain authorization from the account that owns or is permitted to access the intended files.
5. Google returns an authorization code to the selected callback. The OAuth provider exchanges it for an access token and, when the authorization grants offline access, a refresh token. The provider manages renewal and supplies only the current access token to Git LFS through the environment variable below. No client JSON or token should be committed. This agent does not itself provision a Google project or implement OAuth consent or refresh.

Official setup references: [Drive API quickstart](https://developers.google.com/workspace/drive/api/quickstart/python), [OAuth for Web applications](https://developers.google.com/identity/protocols/oauth2/web-server), [OAuth for installed applications](https://developers.google.com/identity/protocols/oauth2/native-app), and [Drive scopes](https://developers.google.com/workspace/drive/api/guides/api-specific-auth).

## Configure a repository

Create a separate private folder for your LFS objects, and authorize it through your own Google OAuth client with the `https://www.googleapis.com/auth/drive.file` scope (only files that the app creates or is explicitly permitted to access). Use an access token from an approved local OAuth provider; the provider must manage its expiry and renew it before large transfer operations. This application does not create an OAuth identity, persist tokens, or refresh them automatically. Do not grant the full Drive scope just for this tool. No account, token, client secret, folder ID, or test data is bundled.

From the target repository root, use the absolute path to the executable:

```sh
git lfs install --local
git config --local lfs.standalonetransferagent lfs-dal
git config --local lfs.customtransfer.lfs-dal.path /absolute/path/to/lfs-dal
git config --local lfs.customtransfer.lfs-dal.concurrent false
git config --local lfs-dal.scheme gdrive
git config --local lfs-dal.root /your-private-lfs-folder
git config --local lfs-dal.drive-enabled true
```

Pass your own temporary access token into the Git process as the environment variable `LFS_DAL_GOOGLE_DRIVE_ACCESS_TOKEN` via your approved OAuth provider. Never put the token directly in a command line, repository, or committed configuration. Each authorized machine must configure the adapter locally and use its own appropriate OAuth grant. Don't share personal tokens or folders with a work environment. You can create an LFS tracking rule with `git lfs track` as usual. Git remotes still store only Git objects and LFS pointers.

### Limitations and verification

The predecessor passed a generated 1 MiB upload, fresh checkout, SHA-256 and `git lfs fsck` on Google Drive, plus local corruption and linked-worktree checks. This initial fork passes the offline Rust unit suite and a generated local-filesystem Git LFS push, fresh clone, linked worktree and integrity check on Windows. It generalizes the Drive folder configuration and must be accepted against your own authorized Drive folder before production use. Drive access-token expiry, large-file resumability, concurrent writers, quotas, and cross-account access need deployment-specific validation. Do not treat a successful upload as a substitute for an independent fresh retrieval before evicting original data. Keep independent backups. Git LFS fetch/checkout transfers are separate from ordinary Git hosting.

Upstream OpenDAL includes additional schemes; this fork retains them and its local filesystem/memory test coverage. The explicit local authorization gate above is for Google Drive.

## Debugging

For testing OpenDAL settings, run `lfs-dal --exit`. It exits immediately after initializing OpenDAL.

For more detailed log, configure `lfs-dal` to output log to a file.

```bash
$ git config lfs.customtransfer.lfs-dal.args "--log-output=log-lfs-dal.txt --log-level=debug"
$ git config lfs.customtransfer.lfs-dal.concurrent false  # avoid log interleaving
```

## Alternatives

* [rudolfs][rudolfs] is not a LFS transfer agent but a LFS server implemented in Rust. It supports AWS S3 and local file system.
* [lfsrclone][lfsrclone] is a LFS transfer agent implemented in Python. It runs `rclone` command to transfer data.
* [lfs-os][lfs-os] is a LFS transfer agent implemented in Rust. It uses `object_store` crate.

[custom-transfer]: https://github.com/git-lfs/git-lfs/blob/main/docs/custom-transfers.md

[services]: https://opendal.apache.org/docs/category/services/

[rudolfs]: https://github.com/jasonwhite/rudolfs

[lfsrclone]: https://github.com/Jwink3101/lfsrclone

[lfs-os]: https://github.com/hacksadecimal/lfs-os
