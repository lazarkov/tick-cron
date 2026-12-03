// Package doctor diagnoses "works in my shell, not in cron": it runs a command (or a crontab
// job) both in a cron-like environment and in the user's login-shell environment, then reports
// what differs (PATH, missing binaries, interpreters, variables, shell, working directory, exit
// code) with concrete fixes.
package doctor

import (
	"bufio"
	"bytes"
	"context"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strings"
	"time"

	"tick/api"
	"tick/internal/executor"
)

// Severity ranks findings.
type Severity int

const (
	Info    Severity = iota // context, no action needed
	Warning                 // likely to bite, worth fixing
	Problem                 // will break (or did break) under cron
)

func (s Severity) String() string {
	return [...]string{"info", "warning", "problem"}[s]
}

// Finding is one diagnosis.
type Finding struct {
	Severity Severity
	Title    string
	Detail   string
	Fix      string // concrete suggestion, "" if none
}

// Env is one environment a command can run in.
type Env struct {
	Name  string            // "cron" or "shell"
	Vars  map[string]string // environment variables
	Shell string            // shell that runs the command line
	Dir   string            // working directory
}

func (e Env) path() string { return e.Vars["PATH"] }

// Resolution is where a command word resolves in one environment.
type Resolution struct {
	Path     string // absolute path of the executable, "" if not found
	Problem  string // why it cannot run ("not found", "not executable"), "" if fine
	Shebang  string // interpreter line of a script ("/usr/bin/env python3")
	Interp   string // resolved interpreter path for "#!/usr/bin/env X" scripts
	InterpOK bool
}

// Binary is one command word resolved in both environments.
type Binary struct {
	Word  string
	Cron  Resolution
	Shell Resolution
}

// Options configure a diagnosis.
type Options struct {
	Command string
	Stdin   string
	// Raw means Command is exactly as it would be written in a crontab (so an unescaped % is
	// a bug). False for commands that already went through the crontab parser.
	Raw bool

	Cron  Env // cron-like environment (executor.CronEnv plus crontab env lines; Dir = HOME)
	Shell Env // the user's login-shell environment

	Execute bool              // actually run the command in both environments
	Timeout time.Duration     // per run, default 60s
	Exec    executor.Executor // default &executor.Local{}
}

// Report is the result of a diagnosis.
type Report struct {
	Command  string
	Cron     Env
	Shell    Env
	Binaries []Binary
	CronRun  *api.Run // nil unless Execute
	ShellRun *api.Run
	Findings []Finding
}

// Problems counts findings of severity Problem.
func (r *Report) Problems() int {
	n := 0
	for _, f := range r.Findings {
		if f.Severity == Problem {
			n++
		}
	}
	return n
}

func (r *Report) add(sev Severity, title, detail, fix string) {
	r.Findings = append(r.Findings, Finding{Severity: sev, Title: title, Detail: detail, Fix: fix})
}

// Diagnose analyzes (and, with Execute, runs) the command in both environments.
func Diagnose(ctx context.Context, o Options) *Report {
	r := &Report{Command: o.Command, Cron: o.Cron, Shell: o.Shell}
	if r.Cron.Shell == "" {
		r.Cron.Shell = firstNonEmpty(o.Cron.Vars["SHELL"], executor.CronShell)
	}
	if r.Shell.Shell == "" {
		r.Shell.Shell = firstNonEmpty(o.Shell.Vars["SHELL"], "/bin/sh")
	}
	if r.Cron.Dir == "" {
		r.Cron.Dir = firstNonEmpty(o.Cron.Vars["HOME"], "/")
	}
	if r.Shell.Dir == "" {
		r.Shell.Dir, _ = os.Getwd()
	}

	if o.Raw && UnescapedPercent(o.Command) {
		r.add(Problem, "unescaped % in the command",
			"cron turns every unescaped % into a newline and feeds the rest to stdin, so the command is cut short (date +%Y-%m-%d is the classic case)",
			"escape each % as \\% in the crontab line: "+escapePercent(o.Command))
	}

	r.checkPATH()
	r.checkBinaries(o.Command)
	r.checkVariables(o.Command)
	r.checkShell(o.Command)
	r.checkDirs()

	if o.Execute {
		r.execute(ctx, o)
	}
	sortFindings(r.Findings)
	return r
}

func (r *Report) checkPATH() {
	cronDirs, shellDirs := splitPath(r.Cron.path()), splitPath(r.Shell.path())
	var only []string
	for _, d := range shellDirs {
		if !contains(cronDirs, d) {
			only = appendUnique(only, d)
		}
	}
	if len(only) > 0 {
		r.add(Info, "PATH differs",
			fmt.Sprintf("cron PATH:  %s\nshell PATH: %s\nonly in your shell: %s", r.Cron.path(), r.Shell.path(), strings.Join(only, ":")), "")
	}
}

func (r *Report) checkBinaries(cmd string) {
	var neededDirs []string
	for _, w := range CommandWords(cmd) {
		b := Binary{
			Word:  w.Text,
			Cron:  resolve(w.Text, r.Cron),
			Shell: resolve(w.Text, r.Shell),
		}
		r.Binaries = append(r.Binaries, b)
		c, s := b.Cron, b.Shell
		switch {
		case strings.HasPrefix(c.Problem, "relative path"):
			fix := fmt.Sprintf("use an absolute path, or cd first: cd %s && %s", r.Shell.Dir, cmd)
			if s.Path != "" {
				fix = fmt.Sprintf("use the absolute path %s (or cd %s && ... first)", s.Path, r.Shell.Dir)
			}
			r.add(Problem, fmt.Sprintf("%s: relative path, but cron starts in %s", w.Text, r.Cron.Dir), c.Problem, fix)
		case c.Path == "" && s.Path != "":
			dir := filepath.Dir(s.Path)
			neededDirs = appendUnique(neededDirs, dir)
			r.add(Problem, fmt.Sprintf("%s: not found in cron's PATH", w.Text),
				fmt.Sprintf("your shell finds %s, but cron's PATH (%s) has no %s", s.Path, r.Cron.path(), w.Text),
				fmt.Sprintf("use the absolute path %s in the crontab line", s.Path))
		case c.Path == "" && s.Path == "" && c.Problem != "":
			r.add(Problem, fmt.Sprintf("%s: %s", w.Text, c.Problem), "it fails in your shell too", fixFor(w.Text, c.Problem))
		case c.Problem != "" && s.Problem == "":
			r.add(Problem, fmt.Sprintf("%s: %s under cron", w.Text, c.Problem), "", fixFor(w.Text, c.Problem))
		case c.Problem != "":
			r.add(Problem, fmt.Sprintf("%s: %s", w.Text, c.Problem), "", fixFor(c.Path, c.Problem))
		case c.Path != s.Path && s.Path != "":
			r.add(Warning, fmt.Sprintf("%s: a different binary under cron", w.Text),
				fmt.Sprintf("cron runs %s, your shell runs %s (different version or virtualenv?)", c.Path, s.Path),
				fmt.Sprintf("use the absolute path %s in the crontab line", s.Path))
		}
		if c.Shebang != "" && !c.InterpOK && c.Problem == "" {
			interpWord := strings.TrimSpace(strings.TrimPrefix(c.Shebang, "/usr/bin/env"))
			fix := fmt.Sprintf("change the first line of %s to #!%s", c.Path, firstNonEmpty(s.Interp, "/absolute/path/to/"+interpWord))
			if s.Interp != "" {
				neededDirs = appendUnique(neededDirs, filepath.Dir(s.Interp))
			}
			r.add(Problem, fmt.Sprintf("%s: interpreter %q not found under cron", w.Text, interpWord),
				fmt.Sprintf("%s starts with #!%s, and cron's PATH (%s) has no %s", c.Path, c.Shebang, r.Cron.path(), interpWord), fix)
		}
	}
	if len(neededDirs) > 0 {
		path := strings.Join(append(neededDirs, splitPath(r.Cron.path())...), ":")
		r.add(Problem, "cron's PATH is missing directories your command needs",
			"cron does not read your shell profile, so it never sees the PATH you set there",
			fmt.Sprintf("add this line at the top of the crontab (it applies to every job below it), or use the absolute paths above:\n    PATH=%s", path))
	}
}

func fixFor(path, problem string) string {
	switch {
	case strings.Contains(problem, "not executable"):
		return "make it executable: chmod +x " + path
	case strings.Contains(problem, "relative path"):
		return "use an absolute path, or cd first: cd /the/dir && " + path
	case strings.Contains(problem, "not found"):
		return "check the spelling, or install it; then use its absolute path"
	}
	return ""
}

var secretRe = regexp.MustCompile(`(?i)(pass|secret|token|key|credential|auth)`)

func (r *Report) checkVariables(cmd string) {
	for _, v := range Variables(cmd) {
		if _, inCron := r.Cron.Vars[v]; inCron {
			continue
		}
		val, inShell := r.Shell.Vars[v]
		if !inShell {
			continue
		}
		shown := val
		if secretRe.MatchString(v) {
			shown = "<value>"
		} else if len(shown) > 80 {
			shown = shown[:80] + "…"
		}
		r.add(Problem, fmt.Sprintf("$%s is empty under cron", v),
			fmt.Sprintf("your shell sets %s, but cron only passes SHELL, PATH, HOME, LOGNAME and the crontab's own variables", v),
			fmt.Sprintf("add %s=%s to the crontab above the job (or set it inside the script)", v, shown))
	}
}

func (r *Report) checkShell(cmd string) {
	cs, ss := r.Cron.Shell, r.Shell.Shell
	if cs == ss {
		return
	}
	if b := Bashisms(cmd); len(b) > 0 && !strings.HasSuffix(cs, "bash") && !strings.HasSuffix(cs, "zsh") {
		bash := "/bin/bash"
		if strings.HasSuffix(ss, "bash") {
			bash = ss
		}
		r.add(Problem, "bash syntax, but cron runs "+cs,
			fmt.Sprintf("the command uses %s; %s (dash on Debian/Ubuntu) does not support it", strings.Join(b, ", "), cs),
			fmt.Sprintf("add SHELL=%s to the crontab, or rewrite it in POSIX sh", bash))
		return
	}
	r.add(Info, "different shell", fmt.Sprintf("cron runs the line with %s, your terminal uses %s", cs, ss), "")
}

func (r *Report) checkDirs() {
	if r.Cron.Vars["HOME"] != r.Shell.Vars["HOME"] && r.Shell.Vars["HOME"] != "" {
		r.add(Warning, "HOME differs", fmt.Sprintf("cron HOME=%s, shell HOME=%s", r.Cron.Vars["HOME"], r.Shell.Vars["HOME"]), "")
	}
	if r.Cron.Dir != r.Shell.Dir {
		r.add(Info, "working directory differs",
			fmt.Sprintf("cron starts jobs in %s; you are in %s, so relative paths resolve differently", r.Cron.Dir, r.Shell.Dir), "")
	}
}

func (r *Report) execute(ctx context.Context, o Options) {
	ex := o.Exec
	if ex == nil {
		ex = &executor.Local{KillGrace: time.Second}
	}
	timeout := o.Timeout
	if timeout <= 0 {
		timeout = 60 * time.Second
	}
	run := func(e Env) *api.Run {
		res := ex.Run(ctx, executor.Spec{
			JobID: "doctor", Command: o.Command, Stdin: o.Stdin, Shell: e.Shell, Env: e.Vars, Dir: e.Dir, Timeout: timeout,
		}, time.Now())
		return &res
	}
	r.CronRun, r.ShellRun = run(r.Cron), run(r.Shell)
	c, s := r.CronRun, r.ShellRun
	switch {
	case c.Status == api.RunSucceeded && s.Status == api.RunSucceeded:
		r.add(Info, "runs in both environments", "exit 0 under cron and in your shell", "")
	case c.Status != api.RunSucceeded && s.Status == api.RunSucceeded:
		r.add(Problem, fmt.Sprintf("fails under cron (exit %d), works in your shell", c.ExitCode),
			firstNonEmpty(tailLines(c.StderrTail, 5), c.Reason), "see the findings above for the likely cause")
	case c.Status == api.RunSucceeded && s.Status != api.RunSucceeded:
		r.add(Warning, fmt.Sprintf("works under cron, fails in your shell (exit %d)", s.ExitCode),
			firstNonEmpty(tailLines(s.StderrTail, 5), s.Reason), "")
	default:
		detail := firstNonEmpty(tailLines(c.StderrTail, 5), c.Reason)
		if c.ExitCode != s.ExitCode {
			detail = fmt.Sprintf("cron exit %d, shell exit %d\n%s", c.ExitCode, s.ExitCode, detail)
		}
		r.add(Warning, "fails in both environments", detail, "this is not (only) an environment problem: fix the command first")
	}
}

// resolve finds where word runs in env e, following "#!/usr/bin/env X" shebangs.
func resolve(word string, e Env) Resolution {
	word = os.Expand(word, func(k string) string { return e.Vars[k] })
	var res Resolution
	var p string
	if strings.Contains(word, "/") {
		p = word
		if !filepath.IsAbs(p) {
			p = filepath.Join(e.Dir, p)
		}
		fi, err := os.Stat(p)
		switch {
		case err != nil && !filepath.IsAbs(word):
			res.Problem = fmt.Sprintf("relative path %s does not exist in %s", word, e.Dir)
			return res
		case err != nil:
			res.Problem = "not found"
			return res
		case fi.IsDir():
			res.Problem = "is a directory"
			return res
		case fi.Mode()&0o111 == 0:
			res.Path = p
			res.Problem = "not executable (Permission denied)"
			return res
		}
	} else {
		p = lookPath(word, e.path())
		if p == "" {
			res.Problem = "not found"
			return res
		}
	}
	res.Path = p
	if sb := shebang(p); sb != "" {
		res.Shebang = sb
		res.InterpOK = true
		if f := strings.Fields(sb); len(f) >= 2 && filepath.Base(f[0]) == "env" {
			interp := f[1]
			if interp == "-S" && len(f) >= 3 {
				interp = f[2]
			}
			res.Interp = lookPath(interp, e.path())
			res.InterpOK = res.Interp != ""
		} else if len(f) >= 1 {
			if _, err := os.Stat(f[0]); err != nil {
				res.InterpOK = false
			} else {
				res.Interp = f[0]
			}
		}
	}
	return res
}

// lookPath searches PATH dirs for an executable regular file named name.
func lookPath(name, path string) string {
	for _, dir := range splitPath(path) {
		p := filepath.Join(dir, name)
		if fi, err := os.Stat(p); err == nil && !fi.IsDir() && fi.Mode()&0o111 != 0 {
			return p
		}
	}
	return ""
}

func shebang(path string) string {
	f, err := os.Open(path)
	if err != nil {
		return ""
	}
	defer f.Close()
	line, _ := bufio.NewReader(io.LimitReader(f, 256)).ReadString('\n')
	if !strings.HasPrefix(line, "#!") {
		return ""
	}
	return strings.TrimSpace(line[2:])
}

func splitPath(p string) []string {
	var out []string
	for _, d := range strings.Split(p, ":") {
		if d != "" {
			out = append(out, d)
		}
	}
	return out
}

func contains(list []string, s string) bool {
	for _, x := range list {
		if x == s {
			return true
		}
	}
	return false
}

func appendUnique(list []string, s string) []string {
	if contains(list, s) {
		return list
	}
	return append(list, s)
}

func firstNonEmpty(s ...string) string {
	for _, x := range s {
		if x != "" {
			return x
		}
	}
	return ""
}

func escapePercent(cmd string) string {
	var b strings.Builder
	for i := 0; i < len(cmd); i++ {
		if cmd[i] == '\\' && i+1 < len(cmd) {
			b.WriteByte(cmd[i])
			b.WriteByte(cmd[i+1])
			i++
			continue
		}
		if cmd[i] == '%' {
			b.WriteByte('\\')
		}
		b.WriteByte(cmd[i])
	}
	return b.String()
}

func tailLines(s string, n int) string {
	lines := strings.Split(strings.TrimRight(s, "\n"), "\n")
	if len(lines) > n {
		lines = lines[len(lines)-n:]
	}
	return strings.TrimSpace(strings.Join(lines, "\n"))
}

func sortFindings(f []Finding) {
	// Stable: problems first, then warnings, then info; order within a severity is kept.
	var out []Finding
	for _, sev := range []Severity{Problem, Warning, Info} {
		for _, x := range f {
			if x.Severity == sev {
				out = append(out, x)
			}
		}
	}
	copy(f, out)
}

// LoginShellEnv captures the environment of the user's login shell (shell -l -i), which is
// where PATH tweaks from ~/.profile, ~/.bashrc or ~/.zshrc live. Output noise from rc files is
// ignored thanks to markers. On failure it returns an error; callers usually fall back to
// os.Environ().
func LoginShellEnv(ctx context.Context, shell string) (map[string]string, error) {
	if shell == "" {
		shell = firstNonEmpty(os.Getenv("SHELL"), "/bin/sh")
	}
	ctx, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()
	const begin, end = "__TICK_ENV_BEGIN__", "__TICK_ENV_END__"
	cmd := exec.CommandContext(ctx, shell, "-l", "-i", "-c", "printf '\\n%s\\n' "+begin+"; env; printf '%s\\n' "+end)
	cmd.Stdin = nil
	var out bytes.Buffer
	cmd.Stdout = &out
	cmd.Stderr = io.Discard
	cmd.WaitDelay = time.Second
	if err := cmd.Run(); err != nil && out.Len() == 0 {
		return nil, fmt.Errorf("doctor: %s -l -i: %w", shell, err)
	}
	env, ok := ParseEnvOutput(out.String(), begin, end)
	if !ok {
		return nil, fmt.Errorf("doctor: could not read the environment of %s", shell)
	}
	return env, nil
}

var envKeyRe = regexp.MustCompile(`^[A-Za-z_][A-Za-z0-9_]*=`)

// ParseEnvOutput parses `env` output between begin and end marker lines. Lines that do not
// start with NAME= continue the previous value (values with newlines).
func ParseEnvOutput(s, begin, end string) (map[string]string, bool) {
	i := strings.Index(s, "\n"+begin+"\n")
	j := strings.LastIndex(s, "\n"+end)
	if i < 0 || j < 0 || j < i {
		return nil, false
	}
	body := s[i+len(begin)+2 : j+1]
	env := map[string]string{}
	last := ""
	for _, line := range strings.Split(strings.TrimSuffix(body, "\n"), "\n") {
		if envKeyRe.MatchString(line) {
			k, v, _ := strings.Cut(line, "=")
			env[k] = v
			last = k
		} else if last != "" {
			env[last] += "\n" + line
		}
	}
	return env, true
}
