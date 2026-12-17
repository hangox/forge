#!/usr/bin/env bash
# manager/scripts/seed-gradle-dist.sh
#
# 把某个 gradle 发行版**预先塞进 runner 的 GRADLE_USER_HOME 卷**，让 gradle wrapper 直接命中
# 缓存、不去 services.gradle.org 下载。
#
# 【为什么需要这个】实测 runner-host-01 → services.gradle.org 只有 ~100KB/s，一个 134MB 的发行版
# 要下 22 分钟（阶段①第 2 次构建的绝大部分时间都耗在这）；同一台机器 → 腾讯云镜像实测
# 8.1MB/s，快 80 倍。阶段②要按提交历史反复起构建，跨提交如果 gradle 版本变了就会再触发一次
# 这种下载，累积代价很大。
#
# 【为什么是"预热缓存"而不是"改成镜像地址"】gradle wrapper 的下载地址来自工程内的
# `gradle/wrapper/gradle-wrapper.properties`，**没有**环境变量能覆盖它。要让它走镜像就只能
# 改工程文件——那会污染被同步的源码、并且改变了"回放真实提交历史"这件事本身的保真度。
# 预热缓存绕开了这个矛盾：wrapper 仍然按工程里写的 URL 去找，只是发现本地已经有了。
#
# 【dist 目录名怎么来的】gradle 的 `PathAssembler` 用 `md5(distributionUrl)` 的无符号大整数
# 做 base36 编码当目录名。这里照抄这个算法——已用真实数据核对过：
#   url  = https://services.gradle.org/distributions/gradle-8.7-bin.zip
#   算出 = bhs2wmbdwecv87pi65oeuq5iu
#   实际 = bhs2wmbdwecv87pi65oeuq5iu（wrapper 自己下载时创建的目录名）
# 算错的后果不是报错，是"塞了但 wrapper 找不到、照样去慢速下载"，所以这一步必须对得上。
#
# 用法（在 runner-host-01 上执行）：
#   ./seed-gradle-dist.sh 8.7            # 默认 bin 发行版、默认 forge-gradle-cache 卷
#   ./seed-gradle-dist.sh 8.9 all forge-gradle-cache
set -euo pipefail

VERSION="${1:?用法: $0 <gradle版本> [bin|all] [volume名]}"
KIND="${2:-bin}"
VOLUME="${3:-forge-gradle-cache}"

DIST_NAME="gradle-${VERSION}-${KIND}"
ZIP="${DIST_NAME}.zip"
# 官方 URL 只用来**算目录名**，不用来下载——下载走镜像。
OFFICIAL_URL="https://services.gradle.org/distributions/${ZIP}"
MIRROR_URL="https://mirrors.cloud.tencent.com/gradle/${ZIP}"

# md5 -> 无符号大整数 -> base36（gradle PathAssembler.getHash 的等价实现）
HASH="$(python3 -c "
import hashlib,sys
d=hashlib.md5(sys.argv[1].encode()).digest()
n=int.from_bytes(d,'big')
digits='0123456789abcdefghijklmnopqrstuvwxyz'
s=''
while n:
    s=digits[n%36]+s; n//=36
print(s or '0')
" "$OFFICIAL_URL")"

DEST="wrapper/dists/${DIST_NAME}/${HASH}"
echo "版本      : ${VERSION} (${KIND})"
echo "官方 URL  : ${OFFICIAL_URL}"
echo "镜像 URL  : ${MIRROR_URL}"
echo "目标目录  : <${VOLUME}>/${DEST}"

# 整个操作在一个挂了该卷的临时容器里做：属主必须是 1000:1000，否则构建容器
# （--user 1000:1000）读不了/写不了——这就是 CLAUDE.md 记的那个属主老坑的同一面。
docker run --rm -v "${VOLUME}":/gc -e DEST="$DEST" -e ZIP="$ZIP" -e MIRROR_URL="$MIRROR_URL" \
  -e DIST_NAME="$DIST_NAME" -e VERSION="$VERSION" alpine:3.22 sh -c '
set -e
apk add --no-cache curl unzip >/dev/null 2>&1
D="/gc/$DEST"
if [ -f "$D/$ZIP.ok" ]; then echo "已存在且已标记 ok，跳过"; exit 0; fi
mkdir -p "$D"
echo "下载中（走镜像）..."
curl -fSL --retry 3 -o "$D/$ZIP" "$MIRROR_URL"
echo "解压中..."
# wrapper 期望 zip 解开后在同级目录下得到 gradle-<version>/ 这一层，跟它自己下载解压的
# 结果保持一致；先清掉可能存在的半成品，避免 unzip 交互式询问覆盖。
rm -rf "$D/gradle-$VERSION"
unzip -q "$D/$ZIP" -d "$D"
# .ok 标记文件是 wrapper 判断"这份发行版完整可用"的依据；缺了它 wrapper 会重新下载，
# 也就是白忙一场。文件名固定是 <zip文件名>.ok（跟真实下载产生的布局一致）。
touch "$D/$ZIP.ok"
# 连同上层 dists/<dist-name>/ 一起 chown：`mkdir -p` 建出来的中间目录默认是 root 属主，
# 而构建容器以 uid 1000 运行——留着 root 属主的父目录是个潜在的权限坑（wrapper 需要在
# 这一层写 .lck 之类的文件时会失败），跟 leaf 目录一起处理掉，不留半截。
chown -R 1000:1000 "/gc/wrapper/dists/$DIST_NAME"
echo "完成:"
ls -la "$D"
'
echo "✓ ${DIST_NAME} 已就位（wrapper 将直接命中缓存，不再走 services.gradle.org）"
