# Source this file to prepare the Ubuntu image used by the package checks.
ubuntu_test_image() (
  set -euo pipefail
  local context image=yorishiro-ubuntu-package-test:26.04
  exec 9>"${TMPDIR:-/tmp}/yorishiro-ubuntu-package-test.lock" || exit 1
  flock 9 || exit 1
  context=$(mktemp -d) || exit 1
  trap 'rm -f -- "$context/ca-bundle.crt"; rmdir -- "$context"' EXIT
  cp -L -- /etc/ssl/certs/ca-certificates.crt "$context/ca-bundle.crt" || exit 1
  docker build --tag "$image" --file - "$context" >&2 <<'DOCKERFILE' || exit 1
FROM ubuntu:26.04
# The minimal image has no CA bundle until the package installs ca-certificates.
COPY ca-bundle.crt /usr/local/share/yorishiro-package-test/ca-bundle.crt
RUN sed -i -E \
      -e 's@http://(archive|security)\.ubuntu\.com/ubuntu/@https://azure.archive.ubuntu.com/ubuntu/@g' \
      -e 's@http://ports\.ubuntu\.com/ubuntu-ports@https://ports.ubuntu.com/ubuntu-ports@g' \
      /etc/apt/sources.list.d/ubuntu.sources \
    && printf '%s\n' \
      'Acquire::https::CAInfo "/usr/local/share/yorishiro-package-test/ca-bundle.crt";' \
      'APT::Update::Error-Mode "any";' \
      > /etc/apt/apt.conf.d/99yorishiro-package-test
DOCKERFILE
  printf '%s\n' "$image"
)
