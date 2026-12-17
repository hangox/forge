/**
 * 只有 apk 才给「安装」这一档动作（设计稿：`a.apk` 为真才显示那个按钮）。
 *
 * **PC 侧 `components/detail/Inspector.tsx` 与移动端 `mobile/StatusCardsM.tsx` 共用一份**
 * ——此前是各自一份同名函数，`docs/todo/2026-09-20-Forge-Client-UI-APK-一键安装与参数记忆.md`
 * 这一轮顺手合并（判据：两处判据字面一致，"跨模块合并"这次正好是这个待办的一部分，
 * 不是顺手改动范围外的东西）。
 */
export function isApk(name: unknown): boolean {
  return typeof name === 'string' && /\.apk$/i.test(name.trim())
}
