package com.hangox.intellij.forge.deploy

import com.hangox.intellij.forge.model.StepStatus

/**
 * T13 纯模型：多设备部署结果与局部失败汇总、错误码映射（06-多设备与AVD.md）。
 *
 * 只依赖纯 Kotlin（StepStatus 来自 T8 model，本身无 AS 依赖），可单测。
 * 关键不变量（10 篇 3.2 反证）：adb 判断成功以 exit code 为主，文本只 enrich 已知安装码，
 * 未知文本不得误分类（[installErrorCode] 的正反对照）。
 *
 * ⚠️ 部署编排（设备覆盖、有界并发）由 [ForgeMultiDeviceDeployer] 的固定线程池 streaming
 * 语义实现，不在本文件建模——曾经有一个 [buildDeployPlan]/[partitionConcurrency] 的纯壳
 * （stdlib 一行货），生产代码不调用它们、反证测试护的是死代码，已删除。
 */

/** 一台设备的部署结果（install + launch 各自的终态与错误码）。 */
data class DeviceDeployResult(
    val serial: String,
    val install: StepStatus,
    val installErrorCode: String?,
    val launch: StepStatus,
    val launchErrorCode: String?,
) {
    val installFailed: Boolean get() = install == StepStatus.FAILED
    val launchFailed: Boolean get() = launch == StepStatus.FAILED
    val fullySucceeded: Boolean get() = install == StepStatus.SUCCEEDED && launch == StepStatus.SUCCEEDED

    /** 整台设备被跳过（取消场景：install 和 launch 都 SKIPPED）。 */
    val skipped: Boolean get() = install == StepStatus.SKIPPED && launch == StepStatus.SKIPPED
}

/** 逐设备结果汇总：成功 / 失败 / 跳过各自成桶，不互相污染。 */
data class DeploySummary(
    val total: Int,
    val succeeded: Int,
    val failed: Int,
    val skipped: Int,
) {
    /** 全部设备成功。 */
    val allSucceeded: Boolean get() = succeeded == total

    /** 部分成功（局部失败）——T13 喂给 reducer 的 PARTIAL_FAILURE 判据。跳过不计入失败。 */
    val partial: Boolean get() = succeeded > 0 && failed > 0

    /** 全部失败（没有任何成功；全跳过不算 failed）。 */
    val allFailed: Boolean get() = failed > 0 && succeeded == 0

    /** 全部跳过（用户取消，没有任何设备真正部署）。 */
    val allSkipped: Boolean get() = total > 0 && skipped == total
}

/**
 * 逐设备结果 → 汇总。一台失败不阻塞其它设备；跳过（取消）单独成桶，不落入 failed——
 * N 台全取消得到 allSkipped=true，而不是 allFailed=true。
 */
fun summarizeDeploy(results: List<DeviceDeployResult>): DeploySummary {
    val succeeded = results.count { it.fullySucceeded }
    val failed = results.count { !it.fullySucceeded && !it.skipped }
    val skipped = results.count { it.skipped }
    return DeploySummary(total = results.size, succeeded = succeeded, failed = failed, skipped = skipped)
}

/**
 * adb install 的 exit code + stderr → 设备错误码（06 §一.8 / §一设备错误码）。
 *
 * exit code 是真相：0 = 成功（返回 null）；非 0 才看 stderr——只把已知 `INSTALL_FAILED_*`
 * 前缀 enrich 成 [INSTALL_REJECTED]，其余一律 [INSTALL_UNKNOWN]。未知文本不得误分类成
 * 「确定性拒绝」。
 *
 * [INSTALL_TIMEOUT] 不由 adb 输出产生，需要部署器有真实的安装超时机制才能产出——该机制
 * 当前未实现（T17 接入），本映射不越权声明它已存在。
 */
const val INSTALL_REJECTED = "INSTALL_REJECTED"
const val INSTALL_UNKNOWN = "INSTALL_UNKNOWN"
const val INSTALL_TIMEOUT = "INSTALL_TIMEOUT"
const val LAUNCH_FAILED = "LAUNCH_FAILED"

/** 多设备部署总等待上限（毫秒）。单个 install 卡住不会无限等（T17 遗留⑧）。 */
const val DEFAULT_DEPLOY_TIMEOUT_MS = 30 * 60 * 1000L

fun installErrorCode(exitCode: Int, stderr: String): String? = when {
    exitCode == 0 -> null
    stderr.contains("INSTALL_FAILED_") -> INSTALL_REJECTED
    else -> INSTALL_UNKNOWN
}

/** am start 的 exit code → 设备错误码。0 = 成功；非 0 = LAUNCH_FAILED。 */
fun launchErrorCode(exitCode: Int): String? = if (exitCode == 0) null else LAUNCH_FAILED

/** `am start` 输出文本的解析判定。 */
data class AmStartParseResult(
    val success: Boolean,
    val errorText: String?,
)

/**
 * 纯函数：解析 `am start` 的完整输出文本，判定启动是否成功（T13 MAJOR「launch 假成功」修复）。
 *
 * adb 的 `am start` 对应用层失败（component 不存在 / Activity 缺失 / Intent 不可解析）**不抛
 * 异常、也不给出非 0 退出码**——它只是把以 `Error:` 开头的失败行写进 stdout。若用
 * NullOutputReceiver（丢弃全部输出），这些失败会被静默吞掉、无条件报成功，这就是「launch 假成功」。
 * 因此这里做**双侧扫描**，两侧都看，防空输出/截断输出被误判：
 *
 * - 失败信号（优先）：任一输出行以 `Error:` 开头（大小写敏感——am 失败行固定此前缀，如
 *   `Error: Activity class ... does not exist`）→ FAILED。
 * - 成功信号：输出中必须出现 `Starting: Intent {`（am 成功受理的固定前缀）→ 才算 SUCCEEDED。
 *
 * ⚠️ 边界（不越权承诺）：扫到 `Starting: Intent {` 只代表「启动请求已被 am 受理」，
 * 不等于「App 没有秒崩」——App 存活检测是 T14 Debug attach 的职责，这里不承诺、也不声明。
 */
fun parseAmStartOutput(output: String): AmStartParseResult {
    val errorLine = output.lines().firstOrNull { it.startsWith("Error:") }
    if (errorLine != null) return AmStartParseResult(success = false, errorText = errorLine)

    // 成功信号一：am 正常受理（Starting: Intent {）。
    if (output.contains("Starting: Intent {")) {
        return AmStartParseResult(success = true, errorText = null)
    }

    // 成功信号二：App 已在运行——am 报 `Warning: Activity not started`（如「its current task has
    // been brought to the front」/「delivered to currently running top-most instance」）。此时不打
    // Starting: Intent {，但启动意图已满足，判成功（⑩：前台假阴性修复）。
    if (output.lines().any { it.startsWith("Warning: Activity not started") }) {
        return AmStartParseResult(success = true, errorText = null)
    }

    return AmStartParseResult(success = false, errorText = "未检测到 Starting: Intent {")
}
