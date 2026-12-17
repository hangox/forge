# gradle-executor：真 JDK + 真 Gradle wrapper 场景。
# 见 docs/testing/04-集成测试.md §5.2。
#
# 关键点：镜像内置 projects/gradle-minimal 的真实 gradlew（0755，非伪造）；
# 运行时必须走 `./gradlew`，不能改成 `sh gradlew`，否则丢失 executable bit 的问题会被绕过、测不出来。
#
# 构建期（有网）用 gradle:8.9-jdk17 自带的发行版预热 wrapper 的 distribution 缓存，
# 这样运行期（容器内，可能无网）不需要再联网下载。
#
# 注意：本 Dockerfile 的 build context 必须是 tests/integration/（而非本目录），
# 因为要 COPY 同级的 projects/gradle-minimal/。见 ../../compose.yaml 里的 build.context。
FROM gradle:8.9-jdk17

WORKDIR /project
COPY projects/gradle-minimal/ ./
RUN chmod +x ./gradlew

# 预热 wrapper 的 distribution 缓存（写入 GRADLE_USER_HOME，随镜像层一起保留）。
# help 是無副作用任务，只用来触发 wrapper 的一次性 bootstrap 下载。
RUN ./gradlew --no-daemon help

# 预热阶段的 RUN 默认以 root 执行，写出的 $GRADLE_USER_HOME（/home/gradle/.gradle）
# 和运行时守护进程注册表目录都是 root:root。而生产/测试都要求构建容器以
# --user 1000:1000 运行（见 docs/testing/04 §一）；Gradle 运行时会对自己的缓存目录
# 做 chmod 700，POSIX 语义下非 owner 即便有写权限也无权 chmod —— 单纯放宽权限位
# （chmod a+rwX）测出来是「假通过」，必须真的 chown 成 1000:1000（与生产
# `--user 1000:1000` + `-e HOME=/gradle-cache` 的正确解法一致）才会通过。
# gradle:8.9-jdk17 镜像自带的 gradle 用户本身就是 uid/gid 1000，直接复用。
RUN chown -R gradle:gradle /home/gradle/.gradle /project

ENTRYPOINT ["./gradlew"]
CMD ["forgeFixture", "--no-daemon"]
