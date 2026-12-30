# Installing a release

Download `SHA256SUMS` and the archive for your platform from the same release, such as [v0.3.0](https://github.com/PlainRouteProject/PlainRoute/releases/tag/v0.3.0). Both packages include the static and [multi-site](sites.md) examples.

## Linux x86-64

On Ubuntu 24.04 or a compatible glibc system, run these commands from the download directory. Extraction runs only if the Linux checksum matches.

```sh
grep '  plainroute-linux-x86_64[.]tar[.]gz$' SHA256SUMS | sha256sum --check - &&
  mkdir plainroute-release &&
  tar -xzf plainroute-linux-x86_64.tar.gz -C plainroute-release &&
  cd plainroute-release &&
  ./plainroute check plainroute.static.conf &&
  ./plainroute check plainroute.sites.conf
```

## Windows x86-64

Run this PowerShell block from the download directory.

```powershell
$archive = 'plainroute-windows-x86_64.zip'
$hash = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash
if ((Get-Content .\SHA256SUMS) -notcontains "$hash  $archive") {
    throw 'Windows archive checksum mismatch'
}
Expand-Archive -LiteralPath $archive -DestinationPath .\plainroute-release -ErrorAction Stop
Set-Location .\plainroute-release
.\plainroute.exe check plainroute.static.conf
.\plainroute.exe check plainroute.sites.conf
```

## Containers

Pull `miladsade96/plainroute:latest` to try the newest stable build or pin an existing tag such as `miladsade96/plainroute:v0.3.0`. See [deployment instructions](https://plainrouteproject.github.io/PlainRoute/deployment.html) for running the service, mounting certificates and rolling back.

## Continuous integration and releases

The [workflow](https://github.com/PlainRouteProject/PlainRoute/blob/main/.github/workflows/ci.yml) runs for branch pushes, pull requests, version tags and manual checks. See [GitHub Actions](https://github.com/PlainRouteProject/PlainRoute/actions/workflows/ci.yml) for logs and temporary artifacts.

1. Ubuntu and Windows runners install the pinned Rust toolchain, check formatting, run Clippy with warnings denied, execute unit and integration tests and build optimized x86-64 binaries using Cargo.lock.
2. Linux checks the real systemd service on the disposable VM. It packages the tested binary and CA bundle into the runtime image, verifies its lifecycle and saves that same image. Windows extracts the ZIP and validates the sample configuration with the packaged executable.
3. A separate job verifies both archives, tests the extracted Linux binary and generates `SHA256SUMS`. The `release-files` and `docker-image` artifacts are retained for seven days.
4. Only a pushed stable version tag of the form `vMAJOR.MINOR.PATCH` can publish after all checks pass. A manual run of this build workflow never publishes a release. Version tags bypass the build cache. GitHub write access is limited to the release job. A separate job publishes the tested image to Docker Hub.

## Publishing

Review the commit, update the crate version and lockfile, and check that the tag names a new release. Pushing a tag starts a fresh build. The following is an example for maintainers who intend to publish version 1.2.3.

```sh
git tag -a v1.2.3 -m "Plainroute 1.2.3"
git push origin refs/tags/v1.2.3
```

The [GitHub Release](https://github.com/PlainRouteProject/PlainRoute/releases) job uses the repository's built-in token and refuses to overwrite an existing release. Restrict creation and updates of version tags to trusted maintainers.

The Docker Hub job needs a repository Actions secret named `DOCKERHUB_TOKEN` with write access to [miladsade96/plainroute](https://hub.docker.com/r/miladsade96/plainroute). Use a Docker Hub access token for `miladsade96`. The job pushes the exact version tag, pulls it back, compares the image ID with the tested image and checks the bundled configuration.

The release and image jobs run independently after both platforms and the checksums pass. If one fails, fix the cause and rerun only failed jobs in GitHub Actions while the artifacts are available. Keep the existing Git tag.

## Docker Hub tags and project page

The [Docker Hub workflow](https://github.com/PlainRouteProject/PlainRoute/blob/main/.github/workflows/docker-hub.yml) has two independent jobs.

- **Publish and verify latest** runs after both the GitHub Release and the versioned Docker image succeed. It compares published stable versions numerically and skips older releases, drafts and prereleases. It checks the source revision, copies the version's manifest by digest to `latest`, verifies the registry digest, pulls the result and runs `check`. Promotions run one at a time.
- **Update the Docker Hub project page** runs when [docs/docker-hub.md](docker-hub.md) changes on `main`. The first paragraph below the heading supplies the short description (one line, at most 100 characters). The complete Markdown file supplies the overview. The job checks the public page first, updates only those two fields if needed and reads them back for verification.

For automatic page updates, store a separate personal access token for `miladsade96` as the Actions secret `DOCKERHUB_DESCRIPTION_TOKEN`. Docker Hub description edits can require [Read, Write, Delete permissions](https://github.com/peter-evans/dockerhub-description#action-inputs). Keep the image publishing secret `DOCKERHUB_TOKEN` limited to Read and Write. The overview job never deletes anything. To avoid granting broader access, [edit the page manually](https://docs.docker.com/docker-hub/repos/manage/information/) using the same short description and Markdown, then run `overview` to verify the result without a token.

To retry either operation, open [Actions → Docker Hub](https://github.com/PlainRouteProject/PlainRoute/actions/workflows/docker-hub.yml), choose **Run workflow** on `main` and select `latest` or `overview`. The `latest` target uses the highest published stable release, so its versioned image must already exist. Neither operation creates a release, rebuilds an image or moves a version tag.
