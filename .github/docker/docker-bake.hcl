variable "IMAGE" {
  default = "yorishiro"
}

# Set from Cargo.toml, where the description is written; empty outside the release builds.
variable "DESCRIPTION" {
  default = ""
}

variable "TAG" {
  default = "local"
}

variable "BUILD_SHA" {
  default = "dev"
}

# Holds one directory per edition (ce, ee) with the yorishiro binary the release already built; it stays inside the checkout, which bake may read.
variable "BINARY_DIR" {
  default = "dist-binary"
}

variable "RELEASE_PUSH" {
  default = false
}

variable "EDITION" {
  default = "ee"
  validation {
    condition = contains(["ce", "ee"], EDITION)
    error_message = "EDITION must be ce or ee"
  }
}

variable "ARCH" {
  default = "amd64"
  validation {
    condition = contains(["amd64", "arm64"], ARCH)
    error_message = "ARCH must be amd64 or arm64"
  }
}

target "package-builder" {
  context = "."
  dockerfile = "Dockerfile"
  target = "package-builder"
  tags = ["yorishiro-package-builder"]
  attest = ["type=provenance,disabled=true"]
}

group "default" {
  targets = ["app"]
}

target "app" {
  context = "."
  dockerfile = "Dockerfile"
  args = {
    EDITION = EDITION
    BUILD_SHA = BUILD_SHA
  }
  tags = ["${IMAGE}:${TAG}"]
  annotations = ["manifest:org.opencontainers.image.description=${DESCRIPTION}"]
  attest = ["type=provenance,disabled=true"]
}

target "release" {
  name = "release-${edition}"
  matrix = {
    edition = ["ce", "ee"]
  }
  inherits = ["app"]
  target = "release-image"
  contexts = {
    prebuilt = "${BINARY_DIR}/${edition}"
  }
  args = {
    EDITION = edition
    BUILD_SHA = BUILD_SHA
  }
  platforms = ["linux/${ARCH}"]
  tags = RELEASE_PUSH ? [IMAGE] : ["${IMAGE}:${TAG}-${edition}-${ARCH}"]
  output = RELEASE_PUSH ? ["type=image,push-by-digest=true,name-canonical=true,push=true"] : ["type=cacheonly"]
}
