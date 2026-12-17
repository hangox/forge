package com.hangox.intellij.forge.deploy

import com.android.ddmlib.IDevice
import com.android.ddmlib.InstallException

/**
 * T13 AS 适配层：adb install（06 §一.8：exit code 为真相，文本只 enrich）。
 *
 * ddmlib 的 [IDevice.installPackage] 成功时不返回值、失败时抛 [InstallException]（message 即
 * adb 的失败文本）——适配层把它归约成「成功 / 失败 + 错误文本」，错误码映射走纯函数
 * [installErrorCode]，不在这里判正确性。
 */
class ForgeApkInstaller {

    /** install 结果：成功与否 + 失败文本（成功时 null）。 */
    data class Outcome(val success: Boolean, val errorText: String?)

    /** 安装 APK 到指定设备。失败归约成 [Outcome]（不抛给调用方）。 */
    fun install(device: IDevice, apkPath: String, reinstall: Boolean = true): Outcome = try {
        device.installPackage(apkPath, reinstall)
        Outcome(success = true, errorText = null)
    } catch (e: InstallException) {
        val reason = e.message.orEmpty()
        val detail = if ("INSTALL_FAILED_UPDATE_INCOMPATIBLE" in reason) {
            "设备上的同名应用与本次 APK 签名不一致，已保留应用和数据。请使用相同签名的构建。$reason"
        } else reason
        Outcome(success = false, errorText = detail)
    } catch (e: RuntimeException) {
        // ddmlib 契约上 installPackage 只抛 InstallException；非 InstallException 的运行时异常
        // 若穿透会让 deployer 的 results[serial] 缺失、汇总 NPE——兜底成失败，保住逐设备不变量。
        Outcome(success = false, errorText = e.message)
    }
}
