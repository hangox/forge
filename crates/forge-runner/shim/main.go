// forge-shim —— 远端插件化命令虚拟化的零依赖静态回放与护栏二进制（docs/design/47 §4.4）。
//
// 以软链形式挂在构建容器（如 /run/forge/bin/git -> /srv/forge/.forge-bin/forge-shim）或
// macOS Host 执行器的前置 PATH 中。使用 Go 标准库 + CGO_ENABLED=0 编译为纯静态二进制，
// 可直接只读挂进 distroless / alpine / glibc 等任意构建镜像。
//
// 四步路由决策：
//  1. 命令身份与上下文解析：从 filepath.Base(os.Args[0])（或 FORGE_SHIM_CMD）识别命令名 <cmd>，
//     读取 FORGE_WORKSPACE 与 FORGE_SHIM_RUNTIME_DIR（缺省从 bin/<cmd> 向上一级推导 <shimDir>）。
//  2. 非虚拟化作用域透明透传真命令（剔除 shim bin 目录后在净化 PATH 中查找并 syscall.Exec）：
//     - FORGE_WORKSPACE 未配置，或目标有效目录 effectiveDir 位于 FORGE_WORKSPACE 之外（如 /tmp）；
//     - 从 effectiveDir 向上回溯至 FORGE_WORKSPACE（含根）任意一级物理存在真实 .git 文件或目录
//       （覆盖未排除 .git 的 legacy worktree 或工程内带真实 .git 的嵌套子仓）；
//     - git 子命令为 ls-remote，或 clone 且目标路径位于 FORGE_WORKSPACE 之外。
//  3. 无 .git 工作区内写操作硬拦截：对 init/commit/reset/checkout/gc/push/fetch 等变更型子命令
//     立即向 stderr 打印拒绝原因并以 exit 128 退出。
//  4. 双向 ${FORGE_WORKSPACE} 路径归一化与 <shimDir>/data/<cmd>.json 精确回放：
//     - 命中：原样输出 stdout / stderr 并以 entry.exitCode 退出；
//     - 未命中：向 stderr 打印缺失命令与 .forge/config.toml extra_commands 配置指引，exit 128。
package main

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"syscall"
)

const workspacePlaceholder = "${FORGE_WORKSPACE}"

type commandShimEntry struct {
	Argv     []string `json:"argv"`
	Stdout   string   `json:"stdout"`
	Stderr   string   `json:"stderr"`
	ExitCode int      `json:"exitCode"`
}

type commandShimSnapshot struct {
	Command string             `json:"command"`
	Entries []commandShimEntry `json:"entries"`
}

func main() {
	os.Exit(runMain(os.Args, os.Environ()))
}

func runMain(args []string, environ []string) int {
	if len(args) == 0 {
		fmt.Fprintln(os.Stderr, "[forge-shim] 缺少 argv[0]")
		return 2
	}
	envMap := parseEnvMap(environ)
	cmdName := filepath.Base(args[0])
	if cmdName == "forge-shim" {
		if len(args) > 1 && (args[1] == "--version" || args[1] == "-V") {
			fmt.Println("forge-shim 0.1.0")
			return 0
		}
		if override := envMap["FORGE_SHIM_CMD"]; override != "" {
			cmdName = override
		} else {
			fmt.Fprintln(os.Stderr, "[forge-shim] 请通过命令软链（如 bin/git -> forge-shim）调用，或设置 FORGE_SHIM_CMD")
			return 2
		}
	}

	shimDir, shimBinDir := resolveShimDirs(args[0], envMap)
	rawArgs := args[1:]

	wsRaw := strings.TrimSpace(envMap["FORGE_WORKSPACE"])
	if wsRaw == "" {
		return execRealCommand(cmdName, args, environ, shimBinDir)
	}
	wsClean := filepath.Clean(wsRaw)
	wsReal := resolveExistingPrefixSymlinks(wsClean)

	cwd, err := os.Getwd()
	if err != nil {
		cwd = "/"
	}

	if cmdName == "git" {
		decision := inspectGitInvocation(rawArgs, envMap, cwd, wsClean, wsReal)
		if decision.passthrough {
			return execRealCommandWithFallbackVersion(cmdName, args, environ, shimBinDir, decision.isVersionQuery)
		}
		if decision.blockWrite {
			fmt.Fprintf(
				os.Stderr,
				"fatal: [forge-shim] 远端构建工作区 (%s) 已剥离 .git，禁止在虚拟化工作区内执行写操作 \"git %s\"\n",
				wsClean,
				decision.subcmd,
			)
			return 128
		}
		return replayFromSnapshot(cmdName, shimDir, rawArgs, decision.effectiveReal, wsClean, wsReal)
	}

	// 非 git 的通用虚拟化命令：目标 cwd 在工作区外则透传真命令，工作区内查 <shimDir>/data/<cmd>.json
	cwdReal := resolveExistingPrefixSymlinks(cwd)
	if !isWithinDir(cwdReal, wsReal) {
		return execRealCommand(cmdName, args, environ, shimBinDir)
	}
	return replayFromSnapshot(cmdName, shimDir, rawArgs, cwdReal, wsClean, wsReal)
}

type gitDecision struct {
	passthrough    bool
	isVersionQuery bool
	blockWrite     bool
	subcmd         string
	effectiveReal  string
}

func inspectGitInvocation(rawArgs []string, envMap map[string]string, cwd, wsClean, wsReal string) gitDecision {
	effectiveDir := cwd
	explicitGitDir := envMap["GIT_DIR"]
	explicitWorkTree := envMap["GIT_WORK_TREE"]

	var subcmd string
	var subArgs []string

	i := 0
	for i < len(rawArgs) {
		tok := rawArgs[i]
		if subcmd == "" {
			if tok == "--version" || tok == "-v" {
				return gitDecision{passthrough: true, isVersionQuery: true}
			}
			if tok == "--help" || tok == "-h" {
				return gitDecision{passthrough: true}
			}
			if tok == "-C" && i+1 < len(rawArgs) {
				nextDir := rawArgs[i+1]
				if filepath.IsAbs(nextDir) {
					effectiveDir = filepath.Clean(nextDir)
				} else {
					effectiveDir = filepath.Clean(filepath.Join(effectiveDir, nextDir))
				}
				i += 2
				continue
			}
			if strings.HasPrefix(tok, "-C") && len(tok) > 2 {
				nextDir := tok[2:]
				if filepath.IsAbs(nextDir) {
					effectiveDir = filepath.Clean(nextDir)
				} else {
					effectiveDir = filepath.Clean(filepath.Join(effectiveDir, nextDir))
				}
				i++
				continue
			}
			if tok == "--git-dir" && i+1 < len(rawArgs) {
				explicitGitDir = rawArgs[i+1]
				i += 2
				continue
			}
			if strings.HasPrefix(tok, "--git-dir=") {
				explicitGitDir = strings.TrimPrefix(tok, "--git-dir=")
				i++
				continue
			}
			if tok == "--work-tree" && i+1 < len(rawArgs) {
				explicitWorkTree = rawArgs[i+1]
				i += 2
				continue
			}
			if strings.HasPrefix(tok, "--work-tree=") {
				explicitWorkTree = strings.TrimPrefix(tok, "--work-tree=")
				i++
				continue
			}
			if tok == "-c" && i+1 < len(rawArgs) {
				i += 2
				continue
			}
			if strings.HasPrefix(tok, "-c") && len(tok) > 2 {
				i++
				continue
			}
			if tok == "--no-pager" || tok == "-p" || tok == "--paginate" || tok == "--no-optional-locks" || tok == "--bare" {
				i++
				continue
			}
			if strings.HasPrefix(tok, "--exec-path") || strings.HasPrefix(tok, "--namespace") || strings.HasPrefix(tok, "--super-prefix") || strings.HasPrefix(tok, "--config-env") {
				i++
				continue
			}
			if strings.HasPrefix(tok, "-") {
				i++
				continue
			}
			subcmd = tok
			subArgs = rawArgs[i+1:]
			break
		}
		i++
	}

	if explicitWorkTree != "" {
		if filepath.IsAbs(explicitWorkTree) {
			effectiveDir = filepath.Clean(explicitWorkTree)
		} else {
			effectiveDir = filepath.Clean(filepath.Join(effectiveDir, explicitWorkTree))
		}
	}
	effectiveReal := resolveExistingPrefixSymlinks(effectiveDir)

	// 若显式指定了 GIT_DIR / --git-dir：若指向工作区外或该路径物理存在，直接透传真 git
	if explicitGitDir != "" {
		gitDirAbs := explicitGitDir
		if !filepath.IsAbs(gitDirAbs) {
			gitDirAbs = filepath.Join(effectiveDir, gitDirAbs)
		}
		gitDirReal := resolveExistingPrefixSymlinks(gitDirAbs)
		if !isWithinDir(gitDirReal, wsReal) {
			return gitDecision{passthrough: true, effectiveReal: effectiveReal}
		}
		if _, err := os.Lstat(gitDirReal); err == nil {
			return gitDecision{passthrough: true, effectiveReal: effectiveReal}
		}
	}

	// ① 目标有效目录不在 FORGE_WORKSPACE 内（如 /tmp 等外部目录）-> 透传真 git
	if !isWithinDir(effectiveReal, wsReal) && !isWithinDir(filepath.Clean(effectiveDir), wsClean) {
		return gitDecision{passthrough: true, effectiveReal: effectiveReal}
	}

	// ② 从 effectiveReal 向上回溯至 wsReal（含根），若物理存在真实 .git 目录或文件 -> 透传真 git
	if hasRealDotGitUpToWorkspace(effectiveReal, wsReal) {
		return gitDecision{passthrough: true, effectiveReal: effectiveReal}
	}

	if subcmd == "" || subcmd == "version" || subcmd == "help" {
		return gitDecision{passthrough: true, isVersionQuery: subcmd == "version", effectiveReal: effectiveReal}
	}

	// ③ 纯远端引用查询 ls-remote -> 透传真 git
	if subcmd == "ls-remote" {
		return gitDecision{passthrough: true, subcmd: subcmd, effectiveReal: effectiveReal}
	}

	// ④ clone：克隆目标在 FORGE_WORKSPACE 之外 -> 透传真 git；写进工作区内 -> exit 128 硬拦截
	if subcmd == "clone" {
		targetDir := resolveCloneTargetDir(subArgs, effectiveReal)
		if targetDir != "" && !isWithinDir(targetDir, wsReal) {
			return gitDecision{passthrough: true, subcmd: subcmd, effectiveReal: effectiveReal}
		}
		return gitDecision{blockWrite: true, subcmd: subcmd, effectiveReal: effectiveReal}
	}

	// ⑤ 无 .git 工作区内的写操作子命令 -> exit 128 硬拦截
	if isMutatingGitCommand(subcmd, subArgs) {
		return gitDecision{blockWrite: true, subcmd: subcmd, effectiveReal: effectiveReal}
	}

	return gitDecision{subcmd: subcmd, effectiveReal: effectiveReal}
}

func resolveCloneTargetDir(subArgs []string, baseDir string) string {
	var positionals []string
	takesValue := map[string]bool{
		"-b": true, "--branch": true, "-o": true, "--origin": true,
		"--depth": true, "--shallow-since": true, "--shallow-exclude": true,
		"--reference": true, "--reference-if-able": true, "--separate-git-dir": true,
		"-c": true, "--config": true, "--upload-pack": true, "-u": true,
		"--template": true, "-j": true, "--jobs": true, "--filter": true,
	}
	for i := 0; i < len(subArgs); i++ {
		a := subArgs[i]
		if a == "--" {
			positionals = append(positionals, subArgs[i+1:]...)
			break
		}
		if takesValue[a] {
			i++
			continue
		}
		if strings.HasPrefix(a, "-") {
			continue
		}
		positionals = append(positionals, a)
	}
	if len(positionals) == 0 {
		return ""
	}
	var rawTarget string
	if len(positionals) >= 2 {
		rawTarget = positionals[1]
	} else {
		// git clone <repo> 未显式给目标目录时，目标落在当前 effectiveDir/<repoBase>
		repo := strings.TrimRight(positionals[0], "/")
		repo = strings.TrimSuffix(repo, ".git")
		idx := strings.LastIndexAny(repo, "/:")
		name := repo
		if idx >= 0 && idx+1 < len(repo) {
			name = repo[idx+1:]
		}
		if name == "" {
			name = "repo"
		}
		rawTarget = filepath.Join(baseDir, name)
	}
	if !filepath.IsAbs(rawTarget) {
		rawTarget = filepath.Join(baseDir, rawTarget)
	}
	return resolveExistingPrefixSymlinks(filepath.Clean(rawTarget))
}

func isMutatingGitCommand(subcmd string, subArgs []string) bool {
	switch subcmd {
	case "init", "commit", "reset", "checkout", "switch", "restore", "clean",
		"gc", "prune", "add", "rm", "mv", "merge", "rebase", "cherry-pick",
		"revert", "stash", "apply", "am", "push", "pull", "fetch", "worktree",
		"bisect", "notes", "replace", "filter-branch", "fast-import",
		"update-ref", "update-index", "read-tree", "commit-tree", "write-tree",
		"repack", "maintenance":
		return true
	case "tag":
		var pos int
		listing := len(subArgs) == 0
		for _, a := range subArgs {
			if a == "-d" || a == "--delete" || a == "-a" || a == "--annotate" || a == "-s" || a == "--sign" || a == "-f" || a == "--force" || strings.HasPrefix(a, "-u") {
				return true
			}
			if a == "-l" || a == "--list" || strings.HasPrefix(a, "--points-at") || strings.HasPrefix(a, "--contains") || strings.HasPrefix(a, "--merged") || strings.HasPrefix(a, "--no-merged") {
				listing = true
			}
			if !strings.HasPrefix(a, "-") {
				pos++
			}
		}
		return !listing && pos > 0
	case "branch":
		for _, a := range subArgs {
			if a == "--show-current" || a == "-a" || a == "--all" || a == "-r" || a == "--remotes" || a == "-l" || a == "--list" || a == "-v" || a == "-vv" ||
				strings.HasPrefix(a, "--contains") || strings.HasPrefix(a, "--points-at") || strings.HasPrefix(a, "--format") {
				continue
			}
			return true
		}
		return false
	case "config":
		hasRead := false
		for _, a := range subArgs {
			if a == "--unset" || a == "--unset-all" || a == "--add" || a == "--replace-all" || a == "--rename-section" || a == "--remove-section" || a == "-e" || a == "--edit" {
				return true
			}
			if a == "--get" || a == "--get-all" || a == "--get-regexp" || a == "-l" || a == "--list" {
				hasRead = true
			}
		}
		return !hasRead
	case "symbolic-ref":
		pos := 0
		for _, a := range subArgs {
			if a == "-d" || a == "--delete" {
				return true
			}
			if !strings.HasPrefix(a, "-") {
				pos++
			}
		}
		return pos >= 2
	case "remote":
		if len(subArgs) == 0 || (len(subArgs) == 1 && subArgs[0] == "-v") || (len(subArgs) >= 2 && subArgs[0] == "get-url") {
			return false
		}
		return true
	case "submodule":
		if len(subArgs) > 0 && subArgs[0] == "status" {
			return false
		}
		return true
	}
	return false
}

func replayFromSnapshot(cmdName, shimDir string, rawArgs []string, effectiveReal, wsClean, wsReal string) int {
	dataPath := filepath.Join(shimDir, "data", cmdName+".json")
	rawBytes, err := os.ReadFile(dataPath)
	if err != nil {
		fmt.Fprintf(
			os.Stderr,
			"fatal: [forge-shim] 无法读取虚拟化命令快照 %s: %v\n请在 .forge/config.toml 中确认已启用 [plugins.%s]\n",
			dataPath,
			err,
			cmdName,
		)
		return 128
	}

	var snap commandShimSnapshot
	if err := json.Unmarshal(rawBytes, &snap); err != nil {
		fmt.Fprintf(os.Stderr, "fatal: [forge-shim] 解析快照 %s 失败: %v\n", dataPath, err)
		return 128
	}

	candidates := buildNormalizedArgvCandidates(cmdName, rawArgs, effectiveReal, wsClean, wsReal)
	for _, cand := range candidates {
		for i := range snap.Entries {
			if sliceEqual(snap.Entries[i].Argv, cand) {
				if snap.Entries[i].Stdout != "" {
					_, _ = os.Stdout.WriteString(snap.Entries[i].Stdout)
				}
				if snap.Entries[i].Stderr != "" {
					_, _ = os.Stderr.WriteString(snap.Entries[i].Stderr)
				}
				return snap.Entries[i].ExitCode
			}
		}
	}

	primaryNorm := rawArgs
	if len(candidates) > 0 {
		primaryNorm = candidates[0]
	}
	exampleCmd := formatExtraCommandExample(primaryNorm)
	fmt.Fprintf(
		os.Stderr,
		"fatal: [forge-shim] 未命中预采集的只读命令快照：%s %s\n"+
			"  归一化查询键: %s\n"+
			"  修法：在项目 .forge/config.toml 的 [plugins.%s] 下补充预采集声明：\n"+
			"    [plugins.%s]\n"+
			"    extra_commands = [\n"+
			"      %q,\n"+
			"    ]\n",
		cmdName,
		strings.Join(rawArgs, " "),
		formatArgvJSON(primaryNorm),
		cmdName,
		cmdName,
		exampleCmd,
	)
	return 128
}

func buildNormalizedArgvCandidates(cmdName string, rawArgs []string, effectiveReal, wsClean, wsReal string) [][]string {
	stripped := rawArgs
	if cmdName == "git" {
		stripped = stripBenignGitGlobals(rawArgs, wsClean, wsReal)
	}
	primary := make([]string, len(stripped))
	for i, tok := range stripped {
		primary[i] = normalizeTokenPath(tok, wsClean, wsReal)
	}
	candidates := [][]string{primary}

	// 若调用发生在工作区子目录（如 cd moduleA && git log -1 --format=%H -- .），
	// 追加一条将相对路径展开为 ${FORGE_WORKSPACE}/<subRel> 的候选以提升命中率。
	if effectiveReal != wsReal && isWithinDir(effectiveReal, wsReal) {
		relSub, err := filepath.Rel(wsReal, effectiveReal)
		if err == nil && relSub != "." && relSub != "" {
			relSubSlash := filepath.ToSlash(relSub)
			alt := make([]string, len(primary))
			afterDashDash := false
			changed := false
			for i, tok := range primary {
				if tok == "--" {
					afterDashDash = true
					alt[i] = tok
					continue
				}
				if afterDashDash && !strings.HasPrefix(tok, workspacePlaceholder) && !filepath.IsAbs(tok) {
					if tok == "." {
						alt[i] = workspacePlaceholder + "/" + relSubSlash
					} else {
						alt[i] = workspacePlaceholder + "/" + relSubSlash + "/" + filepath.ToSlash(strings.TrimPrefix(tok, "./"))
					}
					changed = true
					continue
				}
				alt[i] = tok
			}
			if changed {
				candidates = append(candidates, alt)
			}
		}
	}

	return candidates
}

func stripBenignGitGlobals(argv []string, wsClean, wsReal string) []string {
	var out []string
	seenSub := false
	for i := 0; i < len(argv); i++ {
		tok := argv[i]
		if !seenSub {
			if tok == "--no-optional-locks" || tok == "--no-pager" {
				continue
			}
			if tok == "-c" && i+1 < len(argv) && strings.EqualFold(argv[i+1], "core.quotepath=false") {
				i++
				continue
			}
			if tok == "-C" && i+1 < len(argv) {
				norm := normalizeTokenPath(argv[i+1], wsClean, wsReal)
				if norm == workspacePlaceholder || argv[i+1] == "." {
					i++
					continue
				}
			}
			if !strings.HasPrefix(tok, "-") {
				seenSub = true
			}
		}
		out = append(out, tok)
	}
	return out
}

func normalizeTokenPath(tok, wsClean, wsReal string) string {
	if eqIdx := strings.IndexByte(tok, '='); eqIdx > 0 && strings.HasPrefix(tok, "-") {
		prefix := tok[:eqIdx+1]
		val := tok[eqIdx+1:]
		normVal := normalizePlainPathToken(val, wsClean, wsReal)
		if normVal != val {
			return prefix + normVal
		}
		return tok
	}
	return normalizePlainPathToken(tok, wsClean, wsReal)
}

func normalizePlainPathToken(tok, wsClean, wsReal string) string {
	trimmed := trimTrailingSlashes(tok)
	if trimmed == workspacePlaceholder {
		return workspacePlaceholder
	}
	if strings.HasPrefix(trimmed, workspacePlaceholder+"/") {
		return trimmed
	}

	bases := []string{wsReal, wsClean}
	// 同时尝将可能带软链前缀的绝对路径解析一次再匹配 wsReal
	candidates := []string{trimmed}
	if filepath.IsAbs(trimmed) {
		resolved := resolveExistingPrefixSymlinks(filepath.Clean(trimmed))
		if resolved != trimmed {
			candidates = append(candidates, resolved)
		}
	}

	for _, cand := range candidates {
		for _, base := range bases {
			b := trimTrailingSlashes(base)
			if b == "" || b == "/" {
				continue
			}
			if cand == b {
				return workspacePlaceholder
			}
			if strings.HasPrefix(cand, b+"/") {
				rel := strings.TrimPrefix(cand, b+"/")
				if rel == "" {
					return workspacePlaceholder
				}
				return workspacePlaceholder + "/" + filepath.ToSlash(rel)
			}
		}
	}
	return tok
}

func execRealCommandWithFallbackVersion(cmdName string, args []string, environ []string, shimBinDir string, isVersionQuery bool) int {
	envMap := parseEnvMap(environ)
	cleanPath := buildCleanPath(envMap["PATH"], shimBinDir)
	realBin := findExecutableInPath(cmdName, cleanPath)
	if realBin == "" {
		if isVersionQuery && cmdName == "git" {
			fmt.Println("git version 2.43.0 (forge-shim)")
			return 0
		}
		fmt.Fprintf(
			os.Stderr,
			"fatal: [forge-shim] 透传命令 %q 失败：剔除 shim 目录后在系统 PATH (%s) 中未找到真实可执行文件\n",
			cmdName,
			cleanPath,
		)
		return 127
	}
	cleanEnv := replaceEnvVar(environ, "PATH", cleanPath)
	if err := syscall.Exec(realBin, args, cleanEnv); err != nil {
		fmt.Fprintf(os.Stderr, "fatal: [forge-shim] exec %s 失败: %v\n", realBin, err)
		return 127
	}
	return 0
}

func execRealCommand(cmdName string, args []string, environ []string, shimBinDir string) int {
	return execRealCommandWithFallbackVersion(cmdName, args, environ, shimBinDir, false)
}

func resolveShimDirs(arg0 string, envMap map[string]string) (shimDir string, shimBinDir string) {
	if runtimeDir := strings.TrimSpace(envMap["FORGE_SHIM_RUNTIME_DIR"]); runtimeDir != "" {
		clean := filepath.Clean(runtimeDir)
		return clean, filepath.Join(clean, "bin")
	}
	selfPath := arg0
	if !strings.Contains(selfPath, string(filepath.Separator)) {
		if found := findExecutableInPath(selfPath, envMap["PATH"]); found != "" {
			selfPath = found
		}
	}
	if !filepath.IsAbs(selfPath) {
		if abs, err := filepath.Abs(selfPath); err == nil {
			selfPath = abs
		}
	}
	binDir := filepath.Clean(filepath.Dir(selfPath))
	return filepath.Clean(filepath.Dir(binDir)), binDir
}

func buildCleanPath(rawPath, shimBinDir string) string {
	if rawPath == "" {
		return ""
	}
	shimClean := filepath.Clean(shimBinDir)
	shimReal := resolveExistingPrefixSymlinks(shimClean)

	parts := filepath.SplitList(rawPath)
	kept := make([]string, 0, len(parts))
	for _, p := range parts {
		if p == "" {
			continue
		}
		c := filepath.Clean(p)
		if c == shimClean || c == shimReal {
			continue
		}
		r := resolveExistingPrefixSymlinks(c)
		if r == shimClean || r == shimReal {
			continue
		}
		kept = append(kept, p)
	}
	return strings.Join(kept, string(filepath.ListSeparator))
}

func findExecutableInPath(cmdName, pathEnv string) string {
	if strings.Contains(cmdName, string(filepath.Separator)) {
		if isRegularExecutable(cmdName) {
			return cmdName
		}
		return ""
	}
	for _, dir := range filepath.SplitList(pathEnv) {
		if dir == "" {
			continue
		}
		cand := filepath.Join(dir, cmdName)
		if isRegularExecutable(cand) {
			return cand
		}
	}
	return ""
}

func isRegularExecutable(p string) bool {
	info, err := os.Stat(p)
	if err != nil || info.IsDir() {
		return false
	}
	return info.Mode()&0o111 != 0
}

func hasRealDotGitUpToWorkspace(effectiveReal, wsReal string) bool {
	cur := filepath.Clean(effectiveReal)
	stop := filepath.Clean(wsReal)
	for {
		if _, err := os.Lstat(filepath.Join(cur, ".git")); err == nil {
			return true
		}
		if cur == stop {
			break
		}
		parent := filepath.Dir(cur)
		if parent == cur || !isWithinDir(parent, stop) {
			break
		}
		cur = parent
	}
	return false
}

func isWithinDir(target, root string) bool {
	t := filepath.Clean(target)
	r := filepath.Clean(root)
	if r == "/" {
		return filepath.IsAbs(t)
	}
	return t == r || strings.HasPrefix(t, r+string(filepath.Separator))
}

func resolveExistingPrefixSymlinks(p string) string {
	clean := filepath.Clean(p)
	if resolved, err := filepath.EvalSymlinks(clean); err == nil {
		return filepath.Clean(resolved)
	}
	// 末级可能尚不存在（例如 git clone /tmp/new-repo）：向上寻找已存在祖先解析软链后再拼回后缀
	var tail []string
	cur := clean
	for {
		parent := filepath.Dir(cur)
		if parent == cur {
			return clean
		}
		tail = append([]string{filepath.Base(cur)}, tail...)
		cur = parent
		if resolved, err := filepath.EvalSymlinks(cur); err == nil {
			elems := append([]string{resolved}, tail...)
			return filepath.Clean(filepath.Join(elems...))
		}
	}
}

func trimTrailingSlashes(s string) string {
	if s == "/" {
		return "/"
	}
	return strings.TrimRight(s, "/")
}

func parseEnvMap(environ []string) map[string]string {
	m := make(map[string]string, len(environ))
	for _, kv := range environ {
		if idx := strings.IndexByte(kv, '='); idx > 0 {
			m[kv[:idx]] = kv[idx+1:]
		}
	}
	return m
}

func replaceEnvVar(environ []string, key, value string) []string {
	prefix := key + "="
	out := make([]string, 0, len(environ)+1)
	replaced := false
	for _, kv := range environ {
		if strings.HasPrefix(kv, prefix) {
			if !replaced {
				out = append(out, prefix+value)
				replaced = true
			}
			continue
		}
		out = append(out, kv)
	}
	if !replaced {
		out = append(out, prefix+value)
	}
	return out
}

func sliceEqual(a, b []string) bool {
	if len(a) != len(b) {
		return false
	}
	for i := range a {
		if a[i] != b[i] {
			return false
		}
	}
	return true
}

func formatArgvJSON(argv []string) string {
	b, err := json.Marshal(argv)
	if err != nil {
		return fmt.Sprintf("%v", argv)
	}
	return string(b)
}

func formatExtraCommandExample(argv []string) string {
	quoted := make([]string, len(argv))
	for i, a := range argv {
		if strings.ContainsAny(a, " \t\"'\\") {
			quoted[i] = fmt.Sprintf("'%s'", strings.ReplaceAll(a, "'", "\\'"))
		} else {
			quoted[i] = a
		}
	}
	return strings.Join(quoted, " ")
}
