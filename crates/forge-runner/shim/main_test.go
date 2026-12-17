package main

import (
	"bytes"
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

type shimTestHarness struct {
	t         *testing.T
	rootDir   string
	wsDir     string
	shimDir   string
	gitShim   string
	realBin   string
	cleanPath string
}

func newHarness(t *testing.T, entries []commandShimEntry) *shimTestHarness {
	t.Helper()
	rootDir := t.TempDir()
	shimBinExe := filepath.Join(rootDir, "forge-shim-bin")
	buildCmd := exec.Command("go", "build", "-o", shimBinExe, ".")
	if out, err := buildCmd.CombinedOutput(); err != nil {
		t.Fatalf("编译测试 forge-shim 失败: %v\n%s", err, string(out))
	}

	wsDir := filepath.Join(rootDir, "workspace", "src")
	if err := os.MkdirAll(filepath.Join(wsDir, "moduleA"), 0o755); err != nil {
		t.Fatal(err)
	}

	shimDir := filepath.Join(rootDir, "runtime")
	binDir := filepath.Join(shimDir, "bin")
	dataDir := filepath.Join(shimDir, "data")
	if err := os.MkdirAll(binDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(dataDir, 0o755); err != nil {
		t.Fatal(err)
	}

	gitShim := filepath.Join(binDir, "git")
	if err := os.Symlink(shimBinExe, gitShim); err != nil {
		t.Fatal(err)
	}

	snap := commandShimSnapshot{
		Command: "git",
		Entries: entries,
	}
	raw, err := json.Marshal(snap)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dataDir, "git.json"), raw, 0o644); err != nil {
		t.Fatal(err)
	}

	// 创建一个假“系统真 git”，用来确定性证明透传时真的剔除了 shim PATH 并把控制权交给了系统真命令
	realBinDir := filepath.Join(rootDir, "real-usr-bin")
	if err := os.MkdirAll(realBinDir, 0o755); err != nil {
		t.Fatal(err)
	}
	fakeRealGit := filepath.Join(realBinDir, "git")
	script := "#!/bin/sh\necho \"REAL_GIT_PASSTHROUGH:$*\"\nexit 0\n"
	if err := os.WriteFile(fakeRealGit, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	return &shimTestHarness{
		t:         t,
		rootDir:   rootDir,
		wsDir:     wsDir,
		shimDir:   shimDir,
		gitShim:   gitShim,
		realBin:   realBinDir,
		cleanPath: binDir + string(filepath.ListSeparator) + realBinDir + string(filepath.ListSeparator) + os.Getenv("PATH"),
	}
}

func (h *shimTestHarness) runGit(cwd string, args ...string) (stdout, stderr string, exitCode int) {
	h.t.Helper()
	cmd := exec.Command(h.gitShim, args...)
	cmd.Dir = cwd
	cmd.Env = []string{
		"PATH=" + h.cleanPath,
		"FORGE_WORKSPACE=" + h.wsDir,
		"FORGE_SHIM_RUNTIME_DIR=" + h.shimDir,
		"HOME=" + h.rootDir,
	}
	var outBuf, errBuf bytes.Buffer
	cmd.Stdout = &outBuf
	cmd.Stderr = &errBuf
	err := cmd.Run()
	code := 0
	if err != nil {
		if ee, ok := err.(*exec.ExitError); ok {
			code = ee.ExitCode()
		} else {
			h.t.Fatalf("执行 git shim 异常: %v", err)
		}
	}
	return outBuf.String(), errBuf.String(), code
}

func TestReplayReadonlyAndPreserveExitCodesAndNormalizeWorkspacePath(t *testing.T) {
	h := newHarness(t, []commandShimEntry{
		{
			Argv:     []string{"rev-parse", "--short=8", "HEAD"},
			Stdout:   "354847d1\n",
			Stderr:   "",
			ExitCode: 0,
		},
		{
			Argv:     []string{"symbolic-ref", "--short", "-q", "HEAD"},
			Stdout:   "",
			Stderr:   "",
			ExitCode: 1, // detached HEAD exit 1 保真
		},
		{
			Argv:     []string{"log", "-1", "--format=%H", "--", "${FORGE_WORKSPACE}"},
			Stdout:   "354847d131ee3e0ace05ecb402534202baf7c7c8\n",
			Stderr:   "",
			ExitCode: 0,
		},
		{
			Argv:     []string{"log", "-1", "--format=%s", "--", "${FORGE_WORKSPACE}/moduleA"},
			Stdout:   "feat: moduleA\n",
			Stderr:   "",
			ExitCode: 0,
		},
	})

	out, _, code := h.runGit(h.wsDir, "rev-parse", "--short=8", "HEAD")
	if code != 0 || out != "354847d1\n" {
		t.Fatalf("rev-parse 回放不符: code=%d out=%q", code, out)
	}

	// 验证 detached HEAD 的 exit 1 精确保留
	out, _, code = h.runGit(h.wsDir, "symbolic-ref", "--short", "-q", "HEAD")
	if code != 1 || out != "" {
		t.Fatalf("detached HEAD exit 1 未保留: code=%d out=%q", code, out)
	}

	// 验证绝对工作区路径归一化到 ${FORGE_WORKSPACE}
	out, _, code = h.runGit(h.wsDir, "log", "-1", "--format=%H", "--", h.wsDir)
	if code != 0 || strings.TrimSpace(out) != "354847d131ee3e0ace05ecb402534202baf7c7c8" {
		t.Fatalf("FORGE_WORKSPACE 路径归一化回放失败: code=%d out=%q", code, out)
	}

	// 验证子目录内相对路径 "." 自动归一化到 ${FORGE_WORKSPACE}/moduleA
	out, _, code = h.runGit(filepath.Join(h.wsDir, "moduleA"), "log", "-1", "--format=%s", "--", ".")
	if code != 0 || out != "feat: moduleA\n" {
		t.Fatalf("子目录相对路径归一化回放失败: code=%d out=%q", code, out)
	}
}

func TestBlocksWriteSubcommandsInsideVirtualizedWorkspaceWithExit128(t *testing.T) {
	h := newHarness(t, nil)

	writeCases := [][]string{
		{"init"},
		{"commit", "-m", "bad"},
		{"reset", "--hard", "HEAD"},
		{"checkout", "-b", "new-branch"},
		{"gc"},
		{"clean", "-fdx"},
		{"add", "."},
		{"tag", "v9.9.9"},
		{"clone", "https://example.com/a.git", filepath.Join(h.wsDir, "sub")},
	}
	for _, tc := range writeCases {
		_, errOut, code := h.runGit(h.wsDir, tc...)
		if code != 128 {
			t.Fatalf("写命令 %v 应当返回 exit 128，实际 code=%d stderr=%q", tc, code, errOut)
		}
		if !strings.Contains(errOut, "禁止在虚拟化工作区内执行写操作") {
			t.Fatalf("写命令 %v 错误提示不清晰: %q", tc, errOut)
		}
	}
}

func TestPassthroughOutsideWorkspaceAndRealSubrepoAndLsRemoteAndExternalClone(t *testing.T) {
	h := newHarness(t, nil)

	// 1. 外部目录（如 /tmp 等价外部目录）执行 git init -> 剔除 shim PATH 透传给真 git，不触发虚拟化拦截
	extDir := filepath.Join(h.rootDir, "external-tmp")
	if err := os.MkdirAll(extDir, 0o755); err != nil {
		t.Fatal(err)
	}
	out, errOut, code := h.runGit(extDir, "init")
	if code != 0 || !strings.Contains(out, "REAL_GIT_PASSTHROUGH:init") {
		t.Fatalf("外部目录 git init 应透传真 git: code=%d out=%q err=%q", code, out, errOut)
	}

	// 2. 在工作区内通过 -C 指向外部目录 -> 同样透传真 git
	out, errOut, code = h.runGit(h.wsDir, "-C", extDir, "status")
	if code != 0 || !strings.Contains(out, "REAL_GIT_PASSTHROUGH:-C") {
		t.Fatalf("git -C <外部目录> 应透传真 git: code=%d out=%q err=%q", code, out, errOut)
	}

	// 3. 工作区内 ls-remote -> 透传真 git
	out, errOut, code = h.runGit(h.wsDir, "ls-remote", "https://example.com/repo.git")
	if code != 0 || !strings.Contains(out, "REAL_GIT_PASSTHROUGH:ls-remote") {
		t.Fatalf("git ls-remote 应透传真 git: code=%d out=%q err=%q", code, out, errOut)
	}

	// 4. 工作区内执行 git clone 但克隆目标在外部目录 -> 透传真 git
	out, errOut, code = h.runGit(h.wsDir, "clone", "https://example.com/repo.git", filepath.Join(extDir, "cloned"))
	if code != 0 || !strings.Contains(out, "REAL_GIT_PASSTHROUGH:clone") {
		t.Fatalf("外部目标的 git clone 应透传真 git: code=%d out=%q err=%q", code, out, errOut)
	}

	// 5. 工作区内存在带真实 .git 的嵌套子仓 -> 在该子仓内透传真 git
	nestedRepo := filepath.Join(h.wsDir, "third_party_subrepo")
	if err := os.MkdirAll(filepath.Join(nestedRepo, ".git"), 0o755); err != nil {
		t.Fatal(err)
	}
	out, errOut, code = h.runGit(nestedRepo, "rev-parse", "HEAD")
	if code != 0 || !strings.Contains(out, "REAL_GIT_PASSTHROUGH:rev-parse HEAD") {
		t.Fatalf("嵌套真实 .git 子仓应透传真 git: code=%d out=%q err=%q", code, out, errOut)
	}
}

func TestUnrecordedReadonlyCommandPrintsExtraCommandsGuidanceAndExits128(t *testing.T) {
	h := newHarness(t, []commandShimEntry{})
	_, errOut, code := h.runGit(h.wsDir, "log", "-5", "--oneline")
	if code != 128 {
		t.Fatalf("未命中只读命令应返回 exit 128，实际 %d", code)
	}
	if !strings.Contains(errOut, "extra_commands") || !strings.Contains(errOut, "log -5 --oneline") {
		t.Fatalf("未命中错误提示缺少 extra_commands 配置指引: %q", errOut)
	}
}
