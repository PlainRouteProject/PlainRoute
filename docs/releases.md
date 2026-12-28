# Continuous integration and releases

The [workflow](../.github/workflows/ci.yml) runs for branch pushes, pull requests, version tags and manual checks. See [GitHub Actions](https://github.com/PlainRouteProject/PlainRoute/actions/workflows/ci.yml) for logs and temporary artifacts.

1. Ubuntu and Windows runners install the pinned Rust toolchain, check formatting, run Clippy with warnings denied, execute unit and integration tests and build optimized x86-64 binaries using Cargo.lock.
2. Linux checks the real systemd service on the disposable VM. It packages the tested binary and CA bundle into the runtime image, verifies its lifecycle and saves that same image. Windows extracts the ZIP and validates the sample configuration with the packaged executable.
3. A separate job verifies both archives, tests the extracted Linux binary and generates `SHA256SUMS`. The `release-files` and `docker-image` artifacts are retained for seven days.
4. Only a pushed stable version tag of the form `vMAJOR.MINOR.PATCH` can publish after all checks pass. A manual run never publishes. Version tags bypass the build cache. GitHub write access is limited to the release job. A separate job publishes the tested image to Docker Hub.

## Publishing

Review the commit, update the crate version and lockfile, and check that the tag names a new release. Pushing a tag starts a fresh build. The following is an example for maintainers who intend to publish version 1.2.3.

```sh
git tag -a v1.2.3 -m "Plainroute 1.2.3"
git push origin refs/tags/v1.2.3
```

The [GitHub Release](https://github.com/PlainRouteProject/PlainRoute/releases) job uses the repository's built-in token and refuses to overwrite an existing release. Restrict creation and updates of version tags to trusted maintainers.

The Docker Hub job needs a repository Actions secret named `DOCKERHUB_TOKEN` with write access to [miladsade96/plainroute](https://hub.docker.com/r/miladsade96/plainroute). Use a Docker Hub access token for `miladsade96`. The job pushes the exact version tag, pulls it back, compares the image ID with the tested image and checks the bundled configuration. It leaves `latest` unchanged.

The release and image jobs run independently after both platforms and the checksums pass. If one fails, fix the cause and rerun only failed jobs in GitHub Actions while the artifacts are available. Keep the existing Git tag.

## Installing a release

Download the two archives and `SHA256SUMS` from the same release. On Linux, verify and extract them as follows.

```sh
sha256sum --check SHA256SUMS
mkdir plainroute-release
tar -xzf plainroute-linux-x86_64.tar.gz -C plainroute-release
cd plainroute-release
./plainroute check plainroute.static.conf
```

On Windows, compare `Get-FileHash .\plainroute-windows-x86_64.zip -Algorithm SHA256` with the corresponding line in `SHA256SUMS`, extract the ZIP, then run `.\plainroute.exe check plainroute.static.conf`. Linux binaries target Ubuntu 24.04 or compatible glibc systems. For containers, pull `miladsade96/plainroute:v1.2.3` with the desired published tag. See [deployment instructions](../deploy/README.md) for running the service, mounting certificates and rolling back.
