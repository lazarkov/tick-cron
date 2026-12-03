//go:build unix

package doctor

import (
	"bytes"
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"tick/api"
)

func words(cmd string) string {
	var s []string
	for _, w := range CommandWords(cmd) {
		s = append(s, w.Text)
	}
	return strings.Join(s, " ")
}

func TestCommandWords(t *testing.T) {
	tests := map[string]string{
		"/usr/local/bin/backup.sh":                                   "/usr/local/bin/backup.sh",
		"cd /srv/app && php artisan schedule:run >> /dev/null 2>&1":  "php",
		"FOO=1 timeout -s KILL 60 python3 x.py | gzip > /tmp/o.gz":   "timeout python3 gzip",
		"sudo -u www-data /usr/bin/php /var/www/cron.php":            "sudo /usr/bin/php",
		"if [ -f /x ]; then rsync -a /x /y; fi":                      "rsync",
		`echo "$(date +%F)" > "/tmp/a b"; node 'my app.js'`:          "node date",
		"flock -n /tmp/l.lock /opt/job.sh":                           "flock /opt/job.sh",
		"pg_dump db 2>/tmp/err | aws s3 cp - s3://b/k &>/dev/null":   "pg_dump aws",
		"exec nice -n 10 ionice -c3 tar czf /b.tgz /data":            "nice ionice tar",
		"source venv/bin/activate && python manage.py clearsessions": "python",
		"`which python3` -V; env -i PATH=/bin ls":                    "which env ls",
		"":                                "",
		"unterminated \"quote and `stuff": "unterminated stuff",
	}
	for in, want := range tests {
		if got := words(in); got != want {
			t.Errorf("CommandWords(%q) = %q, want %q", in, got, want)
		}
	}
}

func TestHelpers(t *testing.T) {
	if v := strings.Join(Variables("echo $HOME ${API_TOKEN} $1 $$"), ","); v != "HOME,API_TOKEN" {
		t.Errorf("Variables = %q", v)
	}
	if b := Bashisms("source ~/.venv/bin/activate && [[ -f x ]] && cp a.{txt,bak}"); len(b) != 3 {
		t.Errorf("Bashisms = %v", b)
	}
	if b := Bashisms("/usr/bin/test -f x && . ./env.sh"); len(b) != 0 {
		t.Errorf("false positive bashisms %v", b)
	}
	if !UnescapedPercent("tar czf /b/$(date +%F).tgz") || UnescapedPercent(`date +\%F`) {
		t.Error("UnescapedPercent wrong")
	}
	if escapePercent(`date +%F \%x`) != `date +\%F \%x` {
		t.Error(escapePercent(`date +%F \%x`))
	}
}

func FuzzCommandWords(f *testing.F) {
	for _, s := range []string{"a | b && c", `"x`, "2>&1 >", "$(a `b`)", "\\", "<(x) &>"} {
		f.Add(s)
	}
	f.Fuzz(func(t *testing.T, s string) {
		CommandWords(s)
		Bashisms(s)
		UnescapedPercent(s)
	})
}

// fixture: a "system" bin dir (on cron's PATH) and a "local" bin dir (only on the user's PATH).
type fixture struct {
	sysBin, localBin, home, cwd string
}

func newFixture(t *testing.T) fixture {
	root := t.TempDir()
	f := fixture{
		sysBin: filepath.Join(root, "usr/bin"), localBin: filepath.Join(root, "usr/local/bin"),
		home: filepath.Join(root, "home"), cwd: filepath.Join(root, "proj"),
	}
	for _, d := range []string{f.sysBin, f.localBin, f.home, f.cwd} {
		os.MkdirAll(d, 0o755)
	}
	script(t, filepath.Join(f.localBin, "mytool"), "#!/bin/sh\necho mytool ok\n")
	script(t, filepath.Join(f.localBin, "python3"), "#!/bin/sh\necho py\n")
	script(t, filepath.Join(f.sysBin, "python3"), "#!/bin/sh\necho old py\n")
	script(t, filepath.Join(f.localBin, "node"), "#!/bin/sh\n")
	script(t, filepath.Join(f.cwd, "job.py"), "#!/usr/bin/env node\nconsole.log(1)\n")
	os.WriteFile(filepath.Join(f.cwd, "noexec.sh"), []byte("#!/bin/sh\n"), 0o644)
	return f
}

func script(t *testing.T, path, body string) {
	t.Helper()
	if err := os.WriteFile(path, []byte(body), 0o755); err != nil {
		t.Fatal(err)
	}
}

func (f fixture) options(cmd string) Options {
	return Options{
		Command: cmd,
		Raw:     true,
		Cron: Env{Name: "cron", Shell: "/bin/sh", Dir: f.home, Vars: map[string]string{
			"PATH": f.sysBin + ":/usr/bin:/bin", "HOME": f.home, "SHELL": "/bin/sh", "LOGNAME": "u",
		}},
		Shell: Env{Name: "shell", Shell: "/bin/sh", Dir: f.cwd, Vars: map[string]string{
			"PATH": f.localBin + ":" + f.sysBin + ":/usr/bin:/bin", "HOME": f.home, "SHELL": "/bin/sh",
			"API_TOKEN": "s3cr3t", "DB_NAME": "prod",
		}},
	}
}

func findings(r *Report) string {
	var b bytes.Buffer
	for _, f := range r.Findings {
		b.WriteString(f.Severity.String() + ": " + f.Title + " | " + f.Detail + " | " + f.Fix + "\n")
	}
	return b.String()
}

func TestDiagnoseStatic(t *testing.T) {
	f := newFixture(t)
	tests := []struct {
		name    string
		cmd     string
		mutate  func(*Options)
		want    []string // substrings of findings
		notWant []string
	}{
		{name: "missing binary", cmd: "mytool --sync", want: []string{
			"problem: mytool: not found in cron's PATH",
			"use the absolute path " + filepath.Join(f.localBin, "mytool"),
			"PATH=" + f.localBin + ":" + f.sysBin + ":/usr/bin:/bin",
		}},
		{name: "different binary", cmd: "python3 x.py", want: []string{
			"warning: python3: a different binary under cron", "cron runs " + filepath.Join(f.sysBin, "python3"),
		}},
		{name: "env shebang", cmd: filepath.Join(f.cwd, "job.py"), want: []string{
			`interpreter "node" not found under cron`, "#!" + filepath.Join(f.localBin, "node"),
		}},
		{name: "relative path", cmd: "./noexec.sh", want: []string{"relative path ./noexec.sh does not exist in " + f.home}},
		{name: "not executable", cmd: filepath.Join(f.cwd, "noexec.sh"), want: []string{"not executable", "chmod +x"}},
		{name: "percent", cmd: "tar czf /tmp/b-$(date +%F).tgz /data", want: []string{"unescaped %", `date +\%F`}},
		{name: "variables", cmd: "pg_dump $DB_NAME --token=$API_TOKEN $HOME", want: []string{
			"$DB_NAME is empty under cron", "add DB_NAME=prod", "add API_TOKEN=<value>",
		}, notWant: []string{"s3cr3t", "$HOME is empty"}},
		{name: "bashism", cmd: "source venv/bin/activate && echo ok", mutate: func(o *Options) { o.Shell.Shell = "/bin/bash" },
			want: []string{"bash syntax, but cron runs /bin/sh", "add SHELL=/bin/bash"}},
		{name: "clean", cmd: "/bin/echo hi", notWant: []string{"problem"}},
		{name: "not found anywhere", cmd: "nosuchtool-xyz", want: []string{"problem: nosuchtool-xyz: not found", "fails in your shell too"}},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			o := f.options(tc.cmd)
			if tc.mutate != nil {
				tc.mutate(&o)
			}
			r := Diagnose(context.Background(), o)
			got := findings(r)
			for _, w := range tc.want {
				if !strings.Contains(got, w) {
					t.Errorf("findings missing %q:\n%s", w, got)
				}
			}
			for _, w := range tc.notWant {
				if strings.Contains(got, w) {
					t.Errorf("findings contain %q:\n%s", w, got)
				}
			}
			var out bytes.Buffer
			r.Write(&out) // must not panic; spot-check format
			if !strings.Contains(out.String(), "tick doctor: "+tc.cmd) {
				t.Errorf("bad output:\n%s", out.String())
			}
		})
	}
}

func TestDiagnoseExecute(t *testing.T) {
	f := newFixture(t)
	o := f.options("mytool")
	o.Execute = true
	r := Diagnose(context.Background(), o)
	if r.CronRun == nil || r.CronRun.Status != api.RunFailed || r.CronRun.ExitCode != 127 || r.ShellRun.Status != api.RunSucceeded {
		t.Fatalf("runs: cron %+v shell %+v", r.CronRun, r.ShellRun)
	}
	got := findings(r)
	if !strings.Contains(got, "fails under cron (exit 127), works in your shell") {
		t.Fatalf("findings:\n%s", got)
	}
	if r.Problems() < 2 {
		t.Fatalf("problems = %d", r.Problems())
	}
	if r.Findings[0].Severity != Problem {
		t.Fatal("findings not sorted by severity")
	}
	var out bytes.Buffer
	r.Write(&out)
	for _, want := range []string{"PROBLEM", "fix: use the absolute path", "runs:", "exit 127"} {
		if !strings.Contains(out.String(), want) {
			t.Errorf("output missing %q:\n%s", want, out.String())
		}
	}

	o = f.options("exit 3")
	o.Execute = true
	r = Diagnose(context.Background(), o)
	if got := findings(r); !strings.Contains(got, "fails in both environments") {
		t.Fatalf("findings:\n%s", got)
	}
}

func TestParseEnvOutput(t *testing.T) {
	out := "Welcome!\nPATH=/junk\n\n__B__\nPATH=/usr/local/bin:/usr/bin\nMULTI=a\nb\nHOME=/h\n__E__\ntrailing"
	env, ok := ParseEnvOutput(out, "__B__", "__E__")
	if !ok || env["PATH"] != "/usr/local/bin:/usr/bin" || env["MULTI"] != "a\nb" || env["HOME"] != "/h" || len(env) != 3 {
		t.Fatalf("%v %v", ok, env)
	}
	if _, ok := ParseEnvOutput("no markers", "__B__", "__E__"); ok {
		t.Fatal("parsed without markers")
	}
}

func TestLoginShellEnv(t *testing.T) {
	t.Setenv("HOME", t.TempDir()) // keep the user's profile out of the test
	t.Setenv("ENV", "")
	env, err := LoginShellEnv(context.Background(), "/bin/sh")
	if err != nil {
		t.Skipf("no usable login shell here: %v", err)
	}
	if env["PATH"] == "" {
		t.Fatalf("no PATH in %v", env)
	}
}
