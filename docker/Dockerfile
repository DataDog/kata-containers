# Builder stage
FROM registry.ddbuild.io/images/base/gbi-ubuntu_2404:release AS builder

# GBI images default to a non-root user; switch to root for the apt/install
# steps below. The final image is scratch, so this only affects the builder.
USER root

# The upstream kata-static release to bundle. Defaults to the repo's VERSION
# file so it tracks the fork automatically; override with --build-arg KATA_VERSION.
ARG KATA_VERSION=""

# Install packages
RUN apt-get update && \
    apt-get install -y curl wget unzip xz-utils zstd ca-certificates util-linux && \
    rm -rf /var/lib/apt/lists/*

# Create directory structure. conf/{qemu,qemu-tapnet,qemu-jailnet} mirror the
# multiruntime layout k8s-platform-machine-images bakes into the AMI — the shim
# routes the kata-tapnet / kata-jailnet backends to configs under these dirs.
RUN mkdir -p /kata-build/opt/kata/bin \
             /kata-build/opt/kata/conf/qemu/config.d \
             /kata-build/opt/kata/conf/qemu-tapnet/config.d \
             /kata-build/opt/kata/conf/qemu-jailnet/config.d \
             /kata-build/opt/kata/libexec \
             /kata-build/opt/kata/share/kata-containers \
             /kata-build/etc/containerd/config.d

# Download and extract the upstream kata release bundle for this arch. The version
# defaults to the repo's VERSION file so it tracks the fork automatically.
#
# KATA_PKG selects the bundle. Kata 4.x ships two: kata-go-static (the Go runtime —
# carries configuration-qemu.toml, no runtime-rs/ configs) and kata-static (the
# runtime-rs/Rust runtime — carries the runtime-rs/ configs, no configuration-qemu.toml).
# The Go OCI image uses the former (default); the -rust image passes kata-static.
# We only take qemu/virtiofsd/kernel-adjacent bits; the guest rootfs, shim and
# BASE CONFIG are built from this checkout by CI and COPY'd below (the bundle's
# defaults config ships upstream's allowlist and is no longer used).
ARG KATA_PKG=kata-go-static
ARG TARGETARCH
COPY VERSION /tmp/kata-version
RUN KATA_VERSION="${KATA_VERSION:-$(cat /tmp/kata-version)}" && \
    echo "Downloading ${KATA_PKG} ${KATA_VERSION} (${TARGETARCH})" && \
    wget -q "https://github.com/kata-containers/kata-containers/releases/download/${KATA_VERSION}/${KATA_PKG}-${KATA_VERSION}-${TARGETARCH}.tar.zst" -O /tmp/kata.tar.zst && \
    tar --zstd -xf /tmp/kata.tar.zst -C /kata-build --wildcards \
        './opt/kata/bin/qemu-system-*' \
        './opt/kata/libexec/virtiofsd' \
        './opt/kata/lib/kata-qemu/*' \
        './opt/kata/include/*' \
        './opt/kata/share/*' \
        --exclude \
        './opt/kata/share/kata-containers/*' && \
    # kata bundles edk2 UEFI firmware for every arch (~290MB of cross-arch
    # blobs); keep only the target arch's. arm64 uses aarch64, not 32-bit arm.
    case "${TARGETARCH}" in \
        amd64) keep_edk2='edk2-(i386|x86_64)-' ;; \
        arm64) keep_edk2='edk2-aarch64-' ;; \
        *)     keep_edk2='edk2-' ;; \
    esac && \
    find /kata-build/opt/kata/share/kata-qemu/qemu -maxdepth 1 -name 'edk2-*.fd' \
        | grep -Ev "${keep_edk2}" | xargs -r rm -f && \
    rm -f /tmp/kata.tar.zst

# Copy the guest built with the fork's kata-agent and Datadog overlay.
COPY kata-rootfs-${TARGETARCH}.img /kata-build/opt/kata/share/kata-containers/kata-containers-datadog.img
# Keep the guest inventory with the exact image it describes.
COPY kata-rootfs-${TARGETARCH}.sbom.cdx.gz /kata-build/opt/kata/share/kata-containers/sbom.cdx.gz

# Copy CI-built kernel for the target architecture and rename to datadog convention
COPY tools/packaging/kernel/vmlinux-${TARGETARCH} /kata-build/opt/kata/share/kata-containers/vmlinux-datadog

# Copy the CI-built kernel config alongside the kernel so it ships in the image
COPY tools/packaging/kernel/kernel-config-${TARGETARCH} /kata-build/opt/kata/share/kata-containers/config-datadog

# Copy the CI-built shim binary. SHIM_BINARY selects which one: the Go shim
# (containerd-shim-kata-v2, default) or the Rust shim (containerd-shim-kata-v2-rust,
# passed by the -rust image build). Both are exported at the context root by the
# build-shim / build-shim-rust CI jobs.
ARG SHIM_BINARY=containerd-shim-kata-v2
COPY ${SHIM_BINARY}-${TARGETARCH} /kata-build/opt/kata/bin/containerd-shim-kata-v2
RUN chmod +x /kata-build/opt/kata/bin/containerd-shim-kata-v2

# nodectl uses this client to attach to the guest debug console. The /opt/kata
# image mount hides any copy previously installed in the node image.
COPY kata-runtime-${TARGETARCH} /kata-build/opt/kata/bin/kata-runtime
RUN chmod +x /kata-build/opt/kata/bin/kata-runtime

# Create symlinks for kata-containers.img and vmlinux.container
RUN ln -s /opt/kata/share/kata-containers/kata-containers-datadog.img /kata-build/opt/kata/share/kata-containers/kata-containers.img && \
    ln -s /opt/kata/share/kata-containers/vmlinux-datadog /kata-build/opt/kata/share/kata-containers/vmlinux.container

# Base config, rendered by the build-shim(-rust) CI jobs from this repo's Makefile
# templates (so the fork's DEFENABLEANNOTATIONS allowlist — #139, #144 — ships;
# the upstream bundle's prebuilt config ships upstream's). KATA_BASE_CONFIG selects
# the variant: configuration-qemu (Go shim, default) or configuration-qemu-runtime-rs
# (-rust image; carries the [runtime] identity the Rust shim needs).
ARG KATA_BASE_CONFIG=configuration-qemu
COPY ${KATA_BASE_CONFIG}-${TARGETARCH}.toml /tmp/base-configuration.toml

RUN image=/kata-build/opt/kata/share/kata-containers/kata-containers-datadog.img && \
    start_sector="$(partx --raw --noheadings --nr 1 --output START "$image")" && \
    test -n "$start_sector" && \
    filesystem="$(blkid -p -O "$((start_sector * 512))" -s TYPE -o value "$image")" && \
    if [ "$filesystem" != ext4 ] || ! grep -Eq '^[[:space:]]*rootfs_type[[:space:]]*=[[:space:]]*"ext4"[[:space:]]*$' /tmp/base-configuration.toml; then \
        echo "Expected an ext4 guest disk and QEMU rootfs_type. Detected disk filesystem: $filesystem" >&2; \
        exit 1; \
    fi

# A real copy (not a symlink) is required: kata resolves config.d/ relative to the
# config file's own directory, so the base must live under each conf/<variant>/.
RUN cp -a /tmp/base-configuration.toml /kata-build/opt/kata/conf/qemu/configuration-qemu.toml && \
    cp -a /tmp/base-configuration.toml /kata-build/opt/kata/conf/qemu-tapnet/configuration-qemu-tapnet.toml && \
    cp -a /tmp/base-configuration.toml /kata-build/opt/kata/conf/qemu-jailnet/configuration-qemu-jailnet.toml

# Copy the per-variant override fragments. The multiruntime shim routes the
# kata-tapnet / kata-jailnet backends here via KATA_CONF_FILE, so they must ship in
# the OCI image — otherwise the /opt/kata bind-mount hides the AMI-baked copies and
# multi-runtime breaks.
COPY docker/containerd/config.d/10-override.toml /kata-build/opt/kata/conf/qemu/config.d/10-override.toml
COPY docker/containerd/config.d/qemu-tapnet/10-override.toml /kata-build/opt/kata/conf/qemu-tapnet/config.d/10-override.toml
COPY docker/containerd/config.d/qemu-jailnet/10-override.toml /kata-build/opt/kata/conf/qemu-jailnet/config.d/10-override.toml

COPY docker/containerd/config.d/runtime-rs/20-rootless.toml /tmp/20-rootless.toml
RUN if [ "${KATA_BASE_CONFIG}" = configuration-qemu-runtime-rs ]; then \
        for variant in qemu qemu-tapnet qemu-jailnet; do \
            install -m 0644 /tmp/20-rootless.toml "/kata-build/opt/kata/conf/${variant}/config.d/20-rootless.toml"; \
        done; \
    fi

# Copy containerd runtime dropin
COPY docker/containerd/config.d/20-kata-runtime.toml /kata-build/etc/containerd/config.d/20-kata-runtime.toml

# Kata backend registrations for the containerd-shim-multiruntime registry.
COPY docker/containerd/backends.d/10-kata.toml /kata-build/etc/multiruntime/backends.d/10-kata.toml

# Extension-release metadata so systemd accepts this image as a sysext and
# confext. The NodeInstaller stages the image volume at /var/lib/extensions/kata
# and /var/lib/confexts/kata; systemd requires an extension-release file whose
# name equals the extension name inside each staged tree. It must live under
# usr/ even for opt-only extensions.
RUN mkdir -p /kata-build/usr/lib/extension-release.d \
             /kata-build/etc/extension-release.d && \
    printf 'ID=_any\nVERSION_ID=_any\n' > /kata-build/usr/lib/extension-release.d/extension-release.kata && \
    printf 'ID=_any\nVERSION_ID=_any\n' > /kata-build/etc/extension-release.d/extension-release.kata

# Stamp the image version into /opt/kata so the node-installer validation can
# prove the /opt/kata bind-mounted on the host is THIS OCI image (not the
# AMI-baked copy): the validation compares this file against the tag the kata
# NodeInstaller CR references. CI passes OCI_VERSION as the image tag (the same
# value the image is tagged with). The Dockerfile itself only knows the upstream
# KATA_VERSION, so the DD tag has to come in as a build arg.
ARG OCI_VERSION=""
RUN echo "${OCI_VERSION}" > /kata-build/opt/kata/DATADOG_KATA_VERSION

# Final scratch-based data volume
FROM scratch
# SDP recognizes this classification for scratch-based payload images.
LABEL baseimage.isgbi="scratch"
COPY --from=builder /kata-build/opt/kata /opt/kata
COPY --from=builder /kata-build/etc/containerd /etc/containerd
COPY --from=builder /kata-build/etc/multiruntime /etc/multiruntime
COPY --from=builder /kata-build/usr /usr
COPY --from=builder /kata-build/etc/extension-release.d /etc/extension-release.d
