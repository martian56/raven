# The Raven toolchain: raven, rvpm, and the runtime library, plus the C
# toolchain raven links programs with and git for rvpm dependencies.
#
# Build a program in this image and copy the binary into a small runtime
# image; compiled Raven programs do not need Raven installed to run. musl-tools
# backs `raven build --static`, whose binary runs in a scratch or distroless
# image.
FROM debian:bookworm-slim

# raven never asks gcc for LTO or sanitizers, so drop the LTO compiler and
# the sanitizer runtimes in the same layer that installs them.
RUN apt-get update \
    && apt-get install -y --no-install-recommends gcc libc6-dev musl-tools git ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && rm -f /usr/lib/gcc/x86_64-linux-gnu/*/lto1 \
        /usr/lib/gcc/x86_64-linux-gnu/*/lib*san*.a \
        /usr/lib/gcc/x86_64-linux-gnu/*/lib*san*.so \
        /usr/lib/x86_64-linux-gnu/lib*san.so.* \
    && gcc --version > /dev/null

COPY raven/raven raven/rvpm raven/libraven_runtime*.a /usr/local/bin/

WORKDIR /app
CMD ["raven", "--help"]
