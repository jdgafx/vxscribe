# Reproducible private APK builder (zero host Android SDK). Build context is the repo root:
#   docker build -f android/Dockerfile -t vxscribe-apk .
FROM eclipse-temurin:17-jdk-jammy

ARG GRADLE_VERSION=8.10.2
ENV ANDROID_SDK_ROOT=/opt/android-sdk
ENV ANDROID_HOME=/opt/android-sdk
ENV PATH="/opt/gradle-${GRADLE_VERSION}/bin:${ANDROID_SDK_ROOT}/cmdline-tools/latest/bin:${ANDROID_SDK_ROOT}/platform-tools:${PATH}"

RUN apt-get update && apt-get install -y --no-install-recommends \
    curl unzip ca-certificates \
    && rm -rf /var/lib/apt/lists/*

RUN mkdir -p "${ANDROID_SDK_ROOT}/cmdline-tools" \
    && curl -fsSL https://dl.google.com/android/repository/commandlinetools-linux-11076708_latest.zip -o /tmp/cmdline-tools.zip \
    && unzip -q /tmp/cmdline-tools.zip -d "${ANDROID_SDK_ROOT}/cmdline-tools" \
    && mv "${ANDROID_SDK_ROOT}/cmdline-tools/cmdline-tools" "${ANDROID_SDK_ROOT}/cmdline-tools/latest" \
    && rm /tmp/cmdline-tools.zip

RUN yes | sdkmanager --licenses >/dev/null \
    && sdkmanager "platform-tools" "platforms;android-35" "build-tools;35.0.0"

# No committed Gradle wrapper: a pinned Gradle (AGP 8.7 needs >= 8.9) is installed here instead.
RUN curl -fsSL "https://services.gradle.org/distributions/gradle-${GRADLE_VERSION}-bin.zip" -o /tmp/gradle.zip \
    && unzip -q /tmp/gradle.zip -d /opt \
    && rm /tmp/gradle.zip

COPY android /workspace/android
WORKDIR /workspace/android

# Signing secrets come from `docker run -e ...` and a read-only keystore mount, never the image.
CMD ["sh", "-c", "gradle --no-daemon assembleRelease && cp app/build/outputs/apk/release/app-release.apk /out/vxscribe.apk"]
