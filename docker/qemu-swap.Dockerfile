ARG KATA_BASE_REF
ARG QEMU_SOURCE_REF=registry.ddbuild.io/kata-containers:4.5.0-dd.202653.1@sha256:3c72896db756b45794d718b7a726483a04377fed2b13afb86018befa7c423050

FROM ${QEMU_SOURCE_REF} AS qemu

FROM registry.ddbuild.io/images/base/gbi-ubuntu_2204:release@sha256:da3f8c70026d9c7333ce237ba5c55aba04c569fd9f60db6db57ece52fd5161a0 AS overlay
USER root
ARG OCI_VERSION
ARG TARGETARCH
COPY --from=qemu /opt/kata/bin/ /tmp/qemu-bin/
RUN test -n "${OCI_VERSION}" && \
    mkdir -p /overlay/opt/kata/bin && \
    case "${TARGETARCH}" in \
        amd64) bin=qemu-system-x86_64 ;; \
        arm64) bin=qemu-system-aarch64 ;; \
        *) exit 1 ;; \
    esac && \
    cp -a "/tmp/qemu-bin/${bin}" "/overlay/opt/kata/bin/${bin}" && \
    echo "${OCI_VERSION}" > /overlay/opt/kata/DATADOG_KATA_VERSION

FROM ${KATA_BASE_REF}
COPY --from=overlay /overlay/ /
