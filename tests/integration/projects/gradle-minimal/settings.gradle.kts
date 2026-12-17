// forge 集成测试用最小 Gradle 工程：验证真实 `./gradlew` 启动链路（executable bit、wrapper 校验），
// 不依赖 Android SDK 或外网（distribution 已在 gradle-executor 镜像构建阶段预热进缓存）。
rootProject.name = "gradle-minimal"
