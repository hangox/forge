package com.hangox.intellij.forge.deploy

/**
 * T12 纯模型：设备目标解析与 AVD boot 状态机（06-多设备与AVD.md）。
 *
 * 只依赖纯 Kotlin，不 import AS / ddmlib 内部 API——设备解析与 boot 状态机可以在普通 JVM 单测里
 * 覆盖完成标准的五类路径（在线/离线/超时/取消/物理断开）和 10 篇 3.2 的反证。
 */

/** 设备目标类别（06 §一：在线设备直接用；离线虚拟设备 boot；断开的物理设备不能自动启动）。 */
enum class DeviceTargetKind {
    /** 在线设备（物理或模拟器），可直接安装。 */
    ONLINE,

    /** 离线虚拟设备（AVD），按 boot option 启动后等待 online。 */
    OFFLINE_AVD,

    /** 断开的物理设备——不能自动启动，该设备失败、其它设备继续。 */
    DISCONNECTED_PHYSICAL,
}

/** AVD 启动选项（06 §一 / UC-07：default、cold boot 或 snapshot，UI 显示实际 option）。 */
enum class AvdBootOption { DEFAULT, COLD_BOOT, SNAPSHOT }

/** 解析后的设备目标（保留 AS 选择顺序由调用方列表顺序保证）。 */
data class DeviceTarget(
    /** 唯一标识：在线设备用 serial，离线 AVD 用 target id。 */
    val id: String,
    val kind: DeviceTargetKind,
    /** 仅 [DeviceTargetKind.OFFLINE_AVD] 有意义。 */
    val bootOption: AvdBootOption? = null,
) {
    /** 是否需要 boot 才能安装。 */
    val requiresBoot: Boolean get() = kind == DeviceTargetKind.OFFLINE_AVD

    /** 是否已失败（断开且不能自动启动）。 */
    val unavailable: Boolean get() = kind == DeviceTargetKind.DISCONNECTED_PHYSICAL
}

/** 适配层从 AS target / ddmlib 归约出的纯事实。 */
data class DeviceTargetFact(
    val id: String,
    /** ddmlib `IDevice.isOnline`（离线 AVD 的 target 没有 IDevice，恒 false）。 */
    val online: Boolean,
    /** 是否虚拟设备（AVD / 模拟器）。 */
    val virtual: Boolean,
)

/**
 * 设备目标解析（06 §一规则 2/3/5）：
 * - online → [DeviceTargetKind.ONLINE]；
 * - 离线 + 虚拟 → [DeviceTargetKind.OFFLINE_AVD]（带 boot option）；
 * - 离线 + 物理 → [DeviceTargetKind.DISCONNECTED_PHYSICAL]（失败，不自动启动）。
 */
fun resolveDeviceTarget(fact: DeviceTargetFact, bootOption: AvdBootOption?): DeviceTarget = when {
    fact.online -> DeviceTarget(fact.id, DeviceTargetKind.ONLINE)
    fact.virtual -> DeviceTarget(fact.id, DeviceTargetKind.OFFLINE_AVD, bootOption ?: AvdBootOption.DEFAULT)
    else -> DeviceTarget(fact.id, DeviceTargetKind.DISCONNECTED_PHYSICAL)
}

/**
 * 一批目标的解析：断开设备失败不影响其它设备（返回列表里单独标 DISCONNECTED，不整体抛错）。
 * 保留输入顺序（= AS 选择顺序）。
 */
fun resolveDeviceTargets(facts: List<DeviceTargetFact>, bootOption: (id: String) -> AvdBootOption?): List<DeviceTarget> =
    facts.map { resolveDeviceTarget(it, bootOption(it.id)) }
