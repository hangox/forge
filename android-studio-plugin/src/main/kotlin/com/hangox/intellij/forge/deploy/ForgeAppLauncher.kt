package com.hangox.intellij.forge.deploy

import com.android.ddmlib.AdbCommandRejectedException
import com.android.ddmlib.CollectingOutputReceiver
import com.android.ddmlib.IDevice
import com.android.ddmlib.ShellCommandUnresponsiveException
import com.android.ddmlib.TimeoutException
import java.io.IOException

/**
 * T13 AS 适配层：App 启动（am start）。
 *
 * ddmlib 的 [IDevice.executeShellCommand] 不返回 exit code，且**回调正常结束 ≠ 应用真的启动成功**：
 * `am start` 对应用层失败（component 不存在 / Activity 缺失 / Intent 不可解析）不抛异常，
 * 只是把 `Error:` 开头的失败行写进 stdout。所以这里用 [CollectingOutputReceiver] 把完整输出接回来，
 * 交给纯函数 [parseAmStartOutput] 做双侧扫描（失败行优先 + 启动确认行），而不是只看回调是否正常结束。
 *
 * ⚠️ 边界：扫到 `Starting: Intent {` 只代表「启动请求被 am 受理」，不等于「App 没有秒崩」——
 * App 存活检测是 T14 Debug attach 的职责，这里不承诺。传输层异常（shell 无响应 / adb 拒绝 /
 * 超时 / IO）仍归约成失败；错误码映射走纯函数 [launchErrorCode]。
 */
private val componentPattern = Regex("""[\w.]+/[\w.$]+""")

internal fun amStartCommand(component: String, waitForDebugger: Boolean = false): String {
    require(componentPattern.matches(component)) {
        "am start component 必须是 applicationId/ActivityFQCN：$component"
    }
    // -S 避免应用已在前台时 -D 被忽略。内部 Activity 类名中的 $ 必须原样传入 Android shell。
    val flags = if (waitForDebugger) " -S -D" else ""
    return "am start$flags -n " + component.replace("$", "\\$")
}

class ForgeAppLauncher {

    data class Outcome(val success: Boolean, val errorText: String?)

    /** 启动 App（am start -n package/activity），成功判定走 [parseAmStartOutput]，不再无条件成功。 */
    fun launch(device: IDevice, component: String, waitForDebugger: Boolean = false): Outcome = try {
        val receiver = CollectingOutputReceiver()
        device.executeShellCommand(amStartCommand(component, waitForDebugger), receiver)
        val parsed = parseAmStartOutput(receiver.output)
        Outcome(success = parsed.success, errorText = parsed.errorText)
    } catch (e: ShellCommandUnresponsiveException) {
        Outcome(success = false, errorText = e.message)
    } catch (e: AdbCommandRejectedException) {
        Outcome(success = false, errorText = e.message)
    } catch (e: TimeoutException) {
        Outcome(success = false, errorText = e.message)
    } catch (e: IOException) {
        Outcome(success = false, errorText = e.message)
    }
}
