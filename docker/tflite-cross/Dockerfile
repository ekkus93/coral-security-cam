# Debian 13 arm64 cross compiler, same release as the board (glibc 2.41, GCC 14).
# Builds TensorFlow Lite's C library; see scripts/build-tflite-c.sh.
FROM debian:trixie
RUN dpkg --add-architecture arm64 && apt-get update && \
    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      crossbuild-essential-arm64 g++ cmake make ninja-build git ca-certificates python3 && \
    rm -rf /var/lib/apt/lists/*
