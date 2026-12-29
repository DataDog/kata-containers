ARG QEMU_BUILDER_IMAGE
FROM ${QEMU_BUILDER_IMAGE} AS build

ARG QEMU_VERSION
COPY tools/packaging /src/tools/packaging
WORKDIR /src
RUN test -n "${QEMU_VERSION}" && \
    mkdir -p /share && \
    ARCH="$(uname -m)" \
    QEMU_REPO=https://github.com/qemu/qemu.git \
    QEMU_VERSION_NUM="${QEMU_VERSION}" \
    HYPERVISOR_NAME=kata-qemu \
    PKGVERSION=kata-static \
    BUILD_SUFFIX= \
    PREFIX=/opt/kata \
    QEMU_DESTDIR=/tmp/qemu-static/ \
    QEMU_TARBALL=kata-static-qemu.tar.gz \
    tools/packaging/static-build/qemu/build-qemu.sh

FROM scratch
ARG TARGETARCH
COPY --from=build /share/kata-static-qemu.tar.gz /kata-static-qemu-${TARGETARCH}.tar.gz
