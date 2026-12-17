package com.hangox.intellij.forge

import java.nio.charset.StandardCharsets.UTF_8
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.StandardOpenOption.APPEND
import java.nio.file.StandardOpenOption.CREATE_NEW

/**
 * 正式 SUT 到外部 supervisor 的单向审计文件（ADR-11）。
 *
 * 只有 runId 与 outputDir 两个启动属性同时存在时才启用。它不监听端口、不读取命令，
 * 并且只写最小审计 envelope；业务事件的可选关联字段由后续 T3/T8 追加。
 *
 * **审计边界（P1 决策）**：本文件不承担 Log/Warning/Error 诊断证据——不记录正文，也不为诊断事件
 * 单独写 code/stage/retryable。原因是审计用途是把黑盒截图关联到 reducer/snapshot 事实；诊断取证的
 * 真相源是 external supervisor 已采集的 forge CLI 原始 stdout/stderr。不要借由诊断事件 bump version
 * 或补一条高频 audit 来混淆两种证据职责。
 */
class PluginAuditWriter private constructor(
    private val runId: String,
    private val outputFile: Path,
    private val nowMillis: () -> Long,
) {
    private var state: State = State.UNCREATED
    private var lastFailure: Throwable? = null
    private var nextSequence = 1L

    @Synchronized
    fun emit(event: PluginAuditEvent, serial: String? = null, snapshotVersion: Long? = null, jobId: String? = null) {
        val previousFailure = lastFailure
        if (previousFailure != null) {
            throw IllegalStateException("审计 writer 已 fail-closed，拒绝再次写入", previousFailure)
        }

        val line = buildString {
            append("""{"runId":"${runId.jsonEscape()}","seq":$nextSequence,"timestamp":${nowMillis()},"event":"${event.wireName}"""")
            // 可选关联字段按 ide-protocol pluginAuditEvent 的字段顺序追加（snapshotVersion/jobId/serial），
            // 全部缺省时与旧格式逐字节一致，不影响既有消费者。
            if (snapshotVersion != null) {
                append(""","snapshotVersion":$snapshotVersion""")
            }
            if (jobId != null) {
                append(""","jobId":"${jobId.jsonEscape()}"""")
            }
            if (serial != null) {
                append(""","serial":"${serial.jsonEscape()}"""")
            }
            append("}\n")
        }
        try {
            when (state) {
                State.UNCREATED -> {
                    Files.writeString(outputFile, line, UTF_8, CREATE_NEW)
                    state = State.CREATED_BY_THIS_WRITER
                }
                State.CREATED_BY_THIS_WRITER -> Files.writeString(outputFile, line, UTF_8, APPEND)
            }
            nextSequence += 1
        } catch (error: Throwable) {
            lastFailure = error
            throw error
        }
    }

    private enum class State {
        UNCREATED,
        CREATED_BY_THIS_WRITER,
    }

    companion object {
        const val RUN_ID_PROPERTY = "forge.e2e.runId"
        const val OUTPUT_DIR_PROPERTY = "forge.e2e.outputDir"
        const val FILE_NAME = "plugin-events.ndjson"

        /** 同一 (outputDir, runId) 只允许一个 writer；同一 run 打开多个工程时共享实例，seq 严格递增。 */
        private val writers = java.util.concurrent.ConcurrentHashMap<String, PluginAuditWriter>()

        fun fromSystemProperties(): PluginAuditWriter? =
            create(
                runId = System.getProperty(RUN_ID_PROPERTY),
                outputDir = System.getProperty(OUTPUT_DIR_PROPERTY),
            )

        /**
         * 返回 null 表示正常产品运行，绝不触碰文件系统。
         *
         * 启用后目录必须由外部 supervisor 预先创建。无效路径抛出异常；调用方应把它记录为
         * 测试基础设施故障，但不能让普通 IDE 生命周期因测试参数错误而中断。
         */
        fun create(
            runId: String?,
            outputDir: String?,
            nowMillis: () -> Long = System::currentTimeMillis,
        ): PluginAuditWriter? {
            if (runId.isNullOrBlank() || outputDir.isNullOrBlank()) return null

            val directory = Path.of(outputDir)
            require(directory.isAbsolute) { "$OUTPUT_DIR_PROPERTY 必须是绝对路径" }
            require(Files.isDirectory(directory)) { "$OUTPUT_DIR_PROPERTY 必须是已存在的目录" }

            // NUL 不能出现在路径/runId，作为复合 key 分隔符无歧义；写成转义避免源文件含 0x00 而被 git 当 binary，确保后续改动可 diff/review。
            val key = "$outputDir\u0000$runId"
            return writers.computeIfAbsent(key) {
                PluginAuditWriter(
                    runId = runId,
                    outputFile = directory.resolve(FILE_NAME),
                    nowMillis = nowMillis,
                )
            }
        }
    }
}

enum class PluginAuditEvent(val wireName: String) {
    PROJECT_SERVICE_STARTED("project_service_started"),

    // T8：reducer 快照变化（带 snapshotVersion），供 black-box 截图关联到 reducer 类画面
    // （10-测试与验收.md §1.9 统一关联门禁）。只在快照版本递增时写，不虚构字段。
    SNAPSHOT_CHANGED("snapshot_changed"),

    // Phase 0（T3）只读事实：配置解析、目标解析、variant 可调试性、debugger provider、AVD、XDebug。
    // 这些事件不得虚构 snapshotVersion（ADR-11），因此不写 snapshotVersion 字段。
    PHASE0_CONFIGS_RESOLVED("phase0_configs_resolved"),
    PHASE0_TARGETS_RESOLVED("phase0_targets_resolved"),
    PHASE0_VARIANT_DEBBUGABLE("phase0_variant_debuggable"),
    PHASE0_DEBUGGER_PROVIDER("phase0_debugger_provider"),
    PHASE0_AVD_BOOT_STARTED("phase0_avd_boot_started"),
    PHASE0_AVD_ONLINE("phase0_avd_online"),
    PHASE0_BREAKPOINT_SUSPENDED("phase0_breakpoint_suspended"),
}

private fun String.jsonEscape(): String =
    buildString(length) {
        for (character in this@jsonEscape) {
            when (character) {
                '\\' -> append("\\\\")
                '"' -> append("\\\"")
                '\b' -> append("\\b")
                '' -> append("\\f")
                '\n' -> append("\\n")
                '\r' -> append("\\r")
                '\t' -> append("\\t")
                else -> {
                    if (character.code < 0x20) {
                        append("\\u%04x".format(character.code))
                    } else {
                        append(character)
                    }
                }
            }
        }
    }
