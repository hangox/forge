# 通用跨架构（amd64 / arm64）Android Gradle 构建镜像分层模板。
# 分层原则：按变化频率从低到高排列（基础系统 → JDK → Android SDK/NDK → 项目轻量工具），
# 以便小改动命中底层缓存、减少构建机拉取增量。
FROM ubuntu:24.04

ENV DEBIAN_FRONTEND=noninteractive \
    TZ=Asia/Shanghai \
    LANG=en_US.UTF-8 \
    LC_ALL=en_US.UTF-8

# 1. 基础系统工具与 JDK（变化频率最低）
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates curl wget git unzip zip tzdata locales \
        openjdk-17-jdk python3 \
    && ln -snf "/usr/share/zoneinfo/$TZ" /etc/localtime \
    && echo "$TZ" > /etc/timezone \
    && locale-gen en_US.UTF-8 \
    && rm -rf /var/lib/apt/lists/*

# 架构自适应 JAVA_HOME（同时支持 amd64 与 arm64）
RUN ln -s "/usr/lib/jvm/java-17-openjdk-$(dpkg --print-architecture)" /usr/lib/jvm/default-java
ENV JAVA_HOME=/usr/lib/jvm/default-java
ENV PATH="$JAVA_HOME/bin:$PATH"

# 2. Android SDK cmdline-tools 与常用平台/构建工具（按项目实际版本调整）
ENV ANDROID_HOME=/sdk \
    ANDROID_SDK_ROOT=/sdk
ENV PATH="$ANDROID_HOME/cmdline-tools/latest/bin:$ANDROID_HOME/platform-tools:$PATH"

ARG CMDLINE_TOOLS_URL="https://dl.google.com/android/repository/commandlinetools-linux-11076708_latest.zip"
ARG ANDROID_COMPILE_SDK="35"
ARG ANDROID_BUILD_TOOLS="35.0.0"
ARG ANDROID_NDK_VERSION="26.3.11579264"

RUN mkdir -p "$ANDROID_HOME/cmdline-tools" \
    && curl -fsSL "$CMDLINE_TOOLS_URL" -o /tmp/cmdline-tools.zip \
    && unzip -q /tmp/cmdline-tools.zip -d /tmp/cmdline-unpack \
    && mv /tmp/cmdline-unpack/cmdline-tools "$ANDROID_HOME/cmdline-tools/latest" \
    && rm -rf /tmp/cmdline-tools.zip /tmp/cmdline-unpack \
    && yes | sdkmanager --licenses >/dev/null 2>&1 || true \
    && sdkmanager \
        "platform-tools" \
        "platforms;android-${ANDROID_COMPILE_SDK}" \
        "build-tools;${ANDROID_BUILD_TOOLS}" \
        "ndk;${ANDROID_NDK_VERSION}"

ENV ANDROID_NDK_HOME="$ANDROID_HOME/ndk/${ANDROID_NDK_VERSION}"

# 3. 非 root 运行身份（与 .forge/config.toml 中 user = "1000:1000" 对齐）
RUN install -d -o 1000 -g 1000 /workspace /gradle-cache \
    && chown -R 1000:1000 "$ANDROID_HOME"

WORKDIR /workspace
USER 1000:1000
CMD ["bash"]
