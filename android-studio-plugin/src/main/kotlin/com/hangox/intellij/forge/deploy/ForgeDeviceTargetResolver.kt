package com.hangox.intellij.forge.deploy

import com.android.ddmlib.IDevice
import com.android.sdklib.deviceprovisioner.Snapshot
import com.android.tools.idea.run.AndroidDevice
import com.android.tools.idea.run.DeviceHandleAndroidDevice
import com.intellij.openapi.project.Project

/**
 * AS 选择器中的真实 boot 请求。纯 [AvdBootOption] 保留给模型测试；此类型保留 Snapshot 对象，使 runtime
 * adapter 不会把用户的 BootSnapshot 静默降级为 Default Boot。
 */
data class AvdBootRequest(
    val option: AvdBootOption,
    val snapshot: Snapshot? = null,
)

/**
 * 一次 Run 当下解析出的真实部署目标。
 *
 * [target] 是 reducer/展示使用的纯事实；[stableTargetId] 是 AS selector 的 target identity，只作审计和
 * 将来「离线 AVD boot 后 IDevice.serial ↔ selector target」映射，二者当前不能假定相同。调用方必须把
 * `ddmlibDevice` 的读取放到后台线程：AS 261 的 `AndroidDevice.getDdmlibDevice()` 内部可能 runBlocking。
 */
data class ResolvedDeviceTarget(
    val target: DeviceTarget,
    val stableTargetId: String,
    val bootRequest: AvdBootRequest,
    val androidDevice: AndroidDevice,
    val ddmlibDevice: IDevice?,
) {
    /**
     * 当前 AS 261 本机在线设备与未运行 AVD 都实测为 Handle；其它设备源仍可能是 Template，不能强转崩溃。
     * 已 javap/QA 实测 Handle 有 coldBoot/bootFromSnapshot；非 Handle 调用方应报「暂不支持自动启动」。
     */
    val bootableHandle: DeviceHandleAndroidDevice?
        get() = androidDevice as? DeviceHandleAndroidDevice
}

/**
 * T12 AS 适配层：从 Android Studio 当前 selector 读取多设备目标与 boot option。
 *
 * **唯一选择来源是 `deployment.selector.DevicesSelectedService.getSelectedTargets()`。** QA 2026-09-01
 * 在 AS 261 实测 service 返回两个 selected targets（稳定 `[5554, 5556]`），而
 * `DeviceAndSnapshotComboBoxTarget` 的 provider 投影仍报一台；两条链路不同源，不能用后者代替。
 *
 * 这些 selector 类在 AS 261 Kotlin metadata 中标记为 internal，且其 bytecode=Java 25（69），本插件
 * JDK 21 的 Kotlin/Java 源均不能安全静态链接。反射被严格收口到本类，使用 qa 已验证的精确 FQN/零参
 * getter；任何 API 漂移都会带诊断 fail-loud，绝不回退到数量不一致的 provider 投影。
 *
 * ⚠️ `getDdmlibDevice()` 已 javap、部分 qa runtime 实测；不得从 EDT 调 [resolveSelectedTargets]。
 * Cold/Snapshot 方法签名已实测存在，但本环境没有可触发的 selector 菜单，仍待真机。
 */
class ForgeDeviceTargetResolver(private val project: Project) {

    /** 按 selector 保留的选择顺序归约所有目标，不经过 provider `getAndroidDevices()` 投影。 */
    fun resolveSelectedTargets(): List<ResolvedDeviceTarget> = withAndroidStudioApiFailureHandling(
        diagnosticMessage = "$DEVICE_SELECTOR_INCOMPATIBLE_MESSAGE（$DEVICES_SELECTED_SERVICE_FQN）；" +
            "不回退 provider 投影以免错误部署目标",
    ) {
        val selectorService = Class.forName(DEVICES_SELECTED_SERVICE_FQN)
            .getMethod("getInstance", Project::class.java)
            .invoke(null, project)
            ?: error("$DEVICES_SELECTED_SERVICE_FQN.getInstance 返回 null")
        val selectedTargets = selectorService.invokeZeroArg("getSelectedTargets") as? Iterable<*>
            ?: error("$DEVICES_SELECTED_SERVICE_FQN.getSelectedTargets 未返回 Iterable")

        selectedTargets.map { rawTarget ->
            requireNotNull(rawTarget) { "selector 返回了 null target" }
            val rawDevice = rawTarget.invokeZeroArg("getDevice")
                ?: error("${rawTarget.javaClass.name}.getDevice 返回 null")
            val androidDevice = rawDevice.invokeZeroArg("getAndroidDevice") as? AndroidDevice
                ?: error("${rawDevice.javaClass.name}.getAndroidDevice 不是 AndroidDevice")
            val ddmlibDevice = runCatching { androidDevice.ddmlibDevice }.getOrNull()
            val deviceId = androidDevice.serial ?: androidDevice.name
            val bootRequest = (rawTarget.invokeZeroArg("getBootOption")
                ?: error("${rawTarget.javaClass.name}.getBootOption 返回 null")).toAvdBootRequest()
            val target = resolveDeviceTarget(
                DeviceTargetFact(
                    id = deviceId,
                    online = ddmlibDevice?.isOnline == true,
                    virtual = androidDevice.isVirtual,
                ),
                bootRequest.option,
            )
            ResolvedDeviceTarget(
                target = target,
                stableTargetId = rawTarget.invokeZeroArg("getId")?.toString()
                    ?: error("${rawTarget.javaClass.name}.getId 返回 null"),
                bootRequest = bootRequest,
                androidDevice = androidDevice,
                ddmlibDevice = ddmlibDevice,
            )
        }
    }

    private fun Any.invokeZeroArg(name: String): Any? = javaClass.methods
        .firstOrNull { it.name == name && it.parameterCount == 0 }
        ?.invoke(this)
        ?: error("${javaClass.name} 缺少零参 $name()")

    private fun Any.toAvdBootRequest(): AvdBootRequest = when (javaClass.name) {
        DEFAULT_BOOT_FQN -> AvdBootRequest(AvdBootOption.DEFAULT)
        COLD_BOOT_FQN -> AvdBootRequest(AvdBootOption.COLD_BOOT)
        BOOT_SNAPSHOT_FQN -> AvdBootRequest(
            AvdBootOption.SNAPSHOT,
            invokeZeroArg("getSnapshot") as? Snapshot
                ?: error("$BOOT_SNAPSHOT_FQN.getSnapshot 未返回 Snapshot"),
        )
        else -> error("Android Studio 返回了未知的启动选项：${javaClass.name}")
    }

    private companion object {
        private const val DEVICE_SELECTOR_INCOMPATIBLE_MESSAGE = "当前 Android Studio 的设备选择器 API 与本插件不兼容"
        private const val DEVICES_SELECTED_SERVICE_FQN =
            "com.android.tools.idea.run.deployment.selector.DevicesSelectedService"
        private const val DEFAULT_BOOT_FQN = "com.android.tools.idea.run.deployment.selector.DefaultBoot"
        private const val COLD_BOOT_FQN = "com.android.tools.idea.run.deployment.selector.ColdBoot"
        private const val BOOT_SNAPSHOT_FQN = "com.android.tools.idea.run.deployment.selector.BootSnapshot"
    }
}

/**
 * 跨版本调用 AS 内部/半内部 API 的统一失败收口。**不只是反射的收口**——凡是本插件对
 * `com.android.tools.idea.*` / `com.android.tools.manifest.*` 等 AS 平台 API 的调用，无论是像
 * [ForgeDeviceTargetResolver.resolveSelectedTargets] 那样反射调用，还是像
 * [com.hangox.intellij.forge.context.AndroidStudio261Adapter.resolveOnlineLaunch] 那样直接静态引用
 * 类型（`ActivityLaunchOptionState` / `AndroidRunConfiguration`），跨 AS 版本时都可能因为目标类/方法
 * 缺失而在调用处失败，且失败形态不同（反射多半是 [Exception]，静态引用多半是 [LinkageError]），
 * 都要收口到同一套诊断出口。抽成独立顶层函数是为了脱离 `Project`/调用方类型依赖，可以直接用合成的
 * 抛异常 lambda 单测。
 *
 * 分两支收口而不是共用 `catch (Throwable)`：
 * - [Exception]：反射调用失败（找不到方法/类型不匹配/QA 已知 FQN 之外的返回形状），或平台 API 调用
 *   过程中的其它受检失败。
 * - [LinkageError]：`Class.forName` 默认会初始化目标类；直接静态引用一个类型（如
 *   `rawState as? ActivityLaunchOptionState`）会在该类型首次被 JVM 解析时触发同样的链接检查。
 *   跨版本场景下目标类/方法的 ABI 缺失或变化时，JVM 在 resolve/初始化阶段直接抛
 *   `NoClassDefFoundError` / `ExceptionInInitializerError` / `NoSuchMethodError`——这恰恰是跨 AS
 *   版本场景下最典型的失败形态，必须和 [Exception] 分支一样收口成可见的诊断异常。
 *
 * 🔴 不捕整个 [Throwable]：[OutOfMemoryError] / `ThreadDeath` 等其它 [Error] 不是「版本不兼容」，
 * 不能被这里的诊断文案吞掉、伪装成一个可恢复的兼容性问题——它们必须原样穿透。
 */
internal fun <T> withAndroidStudioApiFailureHandling(diagnosticMessage: String, block: () -> T): T = try {
    block()
} catch (error: Exception) {
    throw IllegalStateException(diagnosticMessage, error)
} catch (error: LinkageError) {
    throw IllegalStateException(diagnosticMessage, error)
}
