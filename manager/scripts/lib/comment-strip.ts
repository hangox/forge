// manager/scripts/lib/comment-strip.ts —— 注释剥离，从 check-semantics-coverage.ts 抽出独立成模块。
//
// 抽出来的唯一理由：check-semantics-coverage.ts 是脚本，import 它就会连顶层扫描一起跑，
// 测试没法只 import 这一个函数；独立成模块后测试（src/__tests__/comment-strip.test.ts）
// 才能对「剥块注释」这一行做定向反证——见那个测试文件头的说明。

// 剥掉 `//` 行注释和块注释（`/*` 起始、`*/` 结束），返回只含代码的文本。
//
// 【为什么必须剥块注释】只剥 `//` 不够——块注释里经常用散文提到别的 schema 名
// （如 allocationStats 的「当时的首选 runner 是谁」、executionStats 的「runner 的
// max_log_bytes」），字段位置复用检测的正则 `\bxxx\b` 会把散文里的名字当成「复用了那个
// schema」，制造假边（allocationStats → runner → 继承 percentage），再经真实字段引用传染给
// buildSnapshotBase/CreateBuildResponse/PostJobResultRequest——正是 2026-08-30 那批
// 「缺 validate_percentage」误报的直接成因。
//
// 【⚠️ 已知局限（reviewer 指出，唯一假阴性方向）】下面这个 naive 正则不看字面量上下文：
// 如果将来 schema/*.ts 里出现一个字符串/正则字面量内含 `/*`（如 `/[/*]/` 或 `"a/*b"`），
// 会被假开成块注释、吃掉到下一个 `*/` 为止的真实代码——**漏报方向，比多报危险**。
// 当前全仓 0 命中，暂时安全；触发条件（有人加含 `/*` 的字面量）由
// src/__tests__/comment-strip.test.ts 的「naive vs 状态机」对照测试当场拦住，
// 到时把本函数换成状态机剥离即可，不要继续在这行 regex 上打补丁。
export function stripLineComments(text: string): string {
  return text.replace(/\/\/.*$/gm, '').replace(/\/\*[\s\S]*?\*\//g, '')
}
