package crontab

import (
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"
)

func parseFixture(t *testing.T, name string, kind Kind) (*File, []Diagnostic) {
	t.Helper()
	path := filepath.Join("..", "..", "testdata", "crontab", name)
	fh, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer fh.Close()
	f, diags, err := Parse(fh, path, kind)
	if err != nil {
		t.Fatal(err)
	}
	return f, diags
}

func parseString(t *testing.T, s string, kind Kind) (*File, []Diagnostic) {
	t.Helper()
	f, diags, err := Parse(strings.NewReader(s), "test", kind)
	if err != nil {
		t.Fatal(err)
	}
	return f, diags
}

type diagWant struct {
	line int
	sev  Severity
	sub  string
}

func checkDiags(t *testing.T, got []Diagnostic, want []diagWant) {
	t.Helper()
	if len(got) != len(want) {
		t.Errorf("got %d diagnostics, want %d:", len(got), len(want))
		for _, d := range got {
			t.Errorf("  %s", d)
		}
		return
	}
	for i, w := range want {
		d := got[i]
		if d.Line != w.line || d.Severity != w.sev || !strings.Contains(d.Message, w.sub) {
			t.Errorf("diag %d = %s, want line %d %s containing %q", i, d, w.line, w.sev, w.sub)
		}
	}
}

func TestUserFixture(t *testing.T) {
	f, diags := parseFixture(t, "user.crontab", User)
	checkDiags(t, diags, []diagWant{{17, Warning, "unescaped %"}})

	wantEnv := map[string]string{
		"SHELL": "/bin/bash", "MAILTO": "ops@example.com", "PATH": "/usr/local/bin:/usr/bin:/bin", "CRON_TZ": "Europe/Berlin",
	}
	if !reflect.DeepEqual(f.Env, wantEnv) {
		t.Errorf("File.Env = %v, want %v", f.Env, wantEnv)
	}
	if len(f.Entries) != 6 {
		t.Fatalf("got %d entries, want 6", len(f.Entries))
	}
	backup := f.Entries[0]
	if backup.Line != 9 || backup.Schedule != "0 2 * * *" || backup.Command != "/usr/local/bin/backup.sh" || backup.Timezone != "" {
		t.Errorf("backup entry = %+v", backup)
	}
	wantAnn := map[string]string{
		"name": "nightly-db", "retries": "3", "backoff": "30s", "timeout": "2h", "lock": "true",
		"expect.file": "/backups/db-*.sql.gz", "expect.newer": "25h", "expect.minsize": "1MB",
		"expect.stdout~": "backup OK", "alert": "slack:#ops", "late": "15m",
	}
	if !reflect.DeepEqual(backup.Annotations, wantAnn) {
		t.Errorf("annotations = %v, want %v", backup.Annotations, wantAnn)
	}
	if len(backup.Env) != 3 || backup.Env["CRON_TZ"] != "" {
		t.Errorf("backup env = %v, want the three lines before it", backup.Env)
	}
	if f.Entries[1].Annotations != nil {
		t.Errorf("annotations leaked to the following entry: %v", f.Entries[1].Annotations)
	}
	if r := f.Entries[2]; !r.Reboot || r.Schedule != "@reboot" || r.Command != "/home/app/start.sh" {
		t.Errorf("reboot entry = %+v", r)
	}
	if d := f.Entries[3]; d.Schedule != "@daily" || d.Command != "find /tmp -mtime +7 -delete" {
		t.Errorf("daily entry = %+v", d)
	}
	rep := f.Entries[4]
	if rep.Timezone != "Europe/Berlin" || rep.Stdin != "" ||
		rep.Command != `echo "report for $(date +%Y-%m-%d)" | mail -s report boss` {
		t.Errorf("report entry = %+v", rep)
	}
	mail := f.Entries[5]
	if mail.Command != `mail -s "monthly" boss` || mail.Stdin != "Hello,\n\nThis is the monthly mail.\n" {
		t.Errorf("mail entry command=%q stdin=%q", mail.Command, mail.Stdin)
	}
	for _, e := range f.Entries {
		if _, err := e.Expr(time.UTC); err != nil && !e.Reboot {
			t.Errorf("line %d: Expr: %v", e.Line, err)
		}
	}
}

func TestSystemFixture(t *testing.T) {
	f, diags := parseFixture(t, "system.crontab", System)
	checkDiags(t, diags, nil)
	if len(f.Entries) != 5 {
		t.Fatalf("got %d entries, want 5", len(f.Entries))
	}
	e := f.Entries[0]
	if e.Line != 6 || e.Schedule != "17 * * * *" || e.User != "root" || e.Command != "cd / && run-parts --report /etc/cron.hourly" {
		t.Errorf("first entry = %+v", e)
	}
	if r := f.Entries[4]; r.User != "www-data" || !r.Reboot || r.Command != "/usr/local/bin/warm-cache" {
		t.Errorf("reboot entry = %+v", r)
	}
}

func TestSystemFixtureAsUserWarns(t *testing.T) {
	_, diags := parseFixture(t, "system.crontab", User)
	n := 0
	for _, d := range diags {
		if strings.Contains(d.Message, "system crontab") {
			n++
		}
	}
	if n != 4 { // the four root lines; www-data is not flagged
		t.Errorf("got %d user-column warnings, want 4: %v", n, diags)
	}
}

func TestInvalidFixture(t *testing.T) {
	f, diags := parseFixture(t, "invalid.crontab", User)
	checkDiags(t, diags, []diagWant{
		{2, Error, "minute field \"61\": value 61 out of range 0-59"},
		{3, Error, "range 18-06 is reversed"},
		{4, Error, "field 5 \"/bin/too-few-fields\" looks like the start of the command"},
		{5, Error, "not a job or environment line"},
		{6, Error, "unknown keyword \"@every5m\""},
		{7, Error, "missing command"},
		{9, Warning, "TZ=Not/AZone is not an IANA zone name"},
		{10, Warning, "expected key=value, got \"colour\""},
		{10, Warning, "unknown key \"retires\""},
	})
	if len(f.Entries) != 1 {
		t.Fatalf("got %d entries, want 1", len(f.Entries))
	}
	e := f.Entries[0]
	want := map[string]string{"name": "orphan", "retires": "3"}
	if e.Line != 11 || !reflect.DeepEqual(e.Annotations, want) || e.Timezone != "" || e.Env["TZ"] != "Not/AZone" {
		t.Errorf("entry = %+v", e)
	}
	if !HasErrors(diags) {
		t.Error("HasErrors = false")
	}
}

func TestNoTrailingNewline(t *testing.T) {
	f, diags := parseFixture(t, "no-newline.crontab", User)
	checkDiags(t, diags, []diagWant{{2, Warning, "missing newline at end of file"}})
	if len(f.Entries) != 2 || f.Entries[1].Command != "/bin/last-line-no-newline" {
		t.Errorf("entries = %+v", f.Entries)
	}
	// A trailing comment without newline is harmless.
	_, diags = parseString(t, "* * * * * x\n# end", User)
	checkDiags(t, diags, nil)
}

func TestSecondsFixture(t *testing.T) {
	f, diags := parseFixture(t, "seconds.crontab", User)
	checkDiags(t, diags, []diagWant{
		{2, Warning, "6-field schedule"},
		{3, Warning, "6-field schedule"},
		{4, Warning, "6-field schedule"},
		{4, Warning, "command starts with \"root\""},
	})
	want := []string{"*/10 * * * * *", "0 0 12 * * ?", "0 30 2 * * *"}
	for i, e := range f.Entries {
		if !e.Seconds || e.Schedule != want[i] {
			t.Errorf("entry %d = %+v", i, e)
		}
	}
	// As a system crontab the third line's 6th token is a field and "root" the user.
	f, diags = parseFixture(t, "seconds.crontab", System)
	checkDiags(t, diags, []diagWant{
		{2, Error, "invalid user \"*\""},
		{3, Error, "invalid user \"?\""},
		{4, Warning, "6-field schedule"},
	})
	if len(f.Entries) != 1 || f.Entries[0].User != "root" || f.Entries[0].Command != "/usr/bin/looks-like-system" {
		t.Errorf("system entries = %+v", f.Entries)
	}
}

func TestLines(t *testing.T) {
	cases := []struct {
		name  string
		in    string
		kind  Kind
		check func(t *testing.T, f *File, diags []Diagnostic)
	}{
		{"leading blanks and tabs", "  \t*/5\t*  * * *\techo hi  \n", User, func(t *testing.T, f *File, d []Diagnostic) {
			if f.Entries[0].Schedule != "*/5 * * * *" || f.Entries[0].Command != "echo hi  " {
				t.Errorf("%+v", f.Entries[0])
			}
		}},
		{"no-log prefix", "-*/5 * * * * echo\n", User, func(t *testing.T, f *File, d []Diagnostic) {
			if !f.Entries[0].NoLog || f.Entries[0].Schedule != "*/5 * * * *" {
				t.Errorf("%+v", f.Entries[0])
			}
		}},
		{"CRLF", "A=1\r\n* * * * * x\r\n", User, func(t *testing.T, f *File, d []Diagnostic) {
			checkDiags(t, d, []diagWant{{1, Warning, "CRLF"}})
			if f.Entries[0].Command != "x" || f.Env["A"] != "1" {
				t.Errorf("%+v %v", f.Entries[0], f.Env)
			}
		}},
		{"env applies to later entries only", "* * * * * a\nX=1\n* * * * * b\nX=2\n", User, func(t *testing.T, f *File, d []Diagnostic) {
			if _, ok := f.Entries[0].Env["X"]; ok || f.Entries[1].Env["X"] != "1" || f.Env["X"] != "2" {
				t.Errorf("%v %v %v", f.Entries[0].Env, f.Entries[1].Env, f.Env)
			}
		}},
		{"CRON_TZ wins over TZ and can be reset", "TZ=Asia/Tokyo\n* * * * * a\nCRON_TZ=UTC\n* * * * * b\nCRON_TZ=\n* * * * * c\n", User, func(t *testing.T, f *File, d []Diagnostic) {
			got := []string{f.Entries[0].Timezone, f.Entries[1].Timezone, f.Entries[2].Timezone}
			if !reflect.DeepEqual(got, []string{"Asia/Tokyo", "UTC", "Asia/Tokyo"}) {
				t.Errorf("timezones %v", got)
			}
		}},
		{"bad CRON_TZ is an error", "CRON_TZ=Mars/Olympus\n", User, func(t *testing.T, f *File, d []Diagnostic) {
			checkDiags(t, d, []diagWant{{1, Error, "unknown time zone"}})
		}},
		{"dollar in env warns", "PATH=$PATH:/opt/bin\n", User, func(t *testing.T, f *File, d []Diagnostic) {
			checkDiags(t, d, []diagWant{{1, Warning, "does not expand variables"}})
			if f.Env["PATH"] != "$PATH:/opt/bin" {
				t.Error(f.Env)
			}
		}},
		{"annotation survives blanks, comments and env", "# tick: name=a\n\n# plain\nX=1\n# tick: timeout=5m\n@hourly x\n", User, func(t *testing.T, f *File, d []Diagnostic) {
			checkDiags(t, d, nil)
			if !reflect.DeepEqual(f.Entries[0].Annotations, map[string]string{"name": "a", "timeout": "5m"}) {
				t.Errorf("%v", f.Entries[0].Annotations)
			}
		}},
		{"orphan annotation warns", "* * * * * x\n# tick: name=late\n", User, func(t *testing.T, f *File, d []Diagnostic) {
			checkDiags(t, d, []diagWant{{2, Warning, "not followed by a job line"}})
		}},
		{"invalid line consumes annotation", "# tick: name=a\n99 * * * * x\n* * * * * y\n", User, func(t *testing.T, f *File, d []Diagnostic) {
			checkDiags(t, d, []diagWant{{2, Error, "out of range"}})
			if f.Entries[0].Annotations != nil {
				t.Errorf("%v", f.Entries[0].Annotations)
			}
		}},
		{"duplicate annotation key", "#tick: name=a name=b\n* * * * * x\n", User, func(t *testing.T, f *File, d []Diagnostic) {
			checkDiags(t, d, []diagWant{{1, Warning, "duplicate key"}})
			if f.Entries[0].Annotations["name"] != "b" {
				t.Error(f.Entries[0].Annotations)
			}
		}},
		{"system missing user", "* * * * *\n", System, func(t *testing.T, f *File, d []Diagnostic) {
			checkDiags(t, d, []diagWant{{1, Error, "missing user and command"}})
		}},
		{"system missing command", "* * * * * root\n", System, func(t *testing.T, f *File, d []Diagnostic) {
			checkDiags(t, d, []diagWant{{1, Error, "missing command after user \"root\""}})
		}},
		{"prose", "Run crontab -e to edit.\n1）脚本\n", User, func(t *testing.T, f *File, d []Diagnostic) {
			checkDiags(t, d, []diagWant{{1, Error, "not a job"}, {2, Error, "not a job"}})
		}},
		{"too few fields", "*/5 * *\n", User, func(t *testing.T, f *File, d []Diagnostic) {
			checkDiags(t, d, []diagWant{{1, Error, "incomplete schedule"}})
		}},
		{"empty input", "", User, func(t *testing.T, f *File, d []Diagnostic) {
			if len(d) != 0 || len(f.Entries) != 0 || f.Env == nil {
				t.Errorf("%v %v", d, f)
			}
		}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			f, diags := parseString(t, tc.in, tc.kind)
			tc.check(t, f, diags)
		})
	}
}

func TestParseEnv(t *testing.T) {
	cases := []struct {
		in, name, value string
		ok              bool
	}{
		{"A=b", "A", "b", true},
		{"A = b ", "A", "b", true},
		{"A=", "A", "", true},
		{`A="b c"`, "A", "b c", true},
		{`A='b c'`, "A", "b c", true},
		{`A="b c`, "A", `"b c`, true},
		{`A="x"y"`, "A", `x"y`, true},
		{`"A B"=c`, "A B", "c", true},
		{"MAILTO=a@b.c # comment", "MAILTO", "a@b.c # comment", true},
		{"* * * * * A=b cmd", "", "", false},
		{"0 * * * * x", "", "", false},
		{"@daily X=1 cmd", "", "", false},
		{"=x", "", "", false},
		{"novalue", "", "", false},
	}
	for _, tc := range cases {
		name, value, ok := parseEnv(tc.in)
		if ok != tc.ok || name != tc.name || value != tc.value {
			t.Errorf("parseEnv(%q) = %q, %q, %v; want %q, %q, %v", tc.in, name, value, ok, tc.name, tc.value, tc.ok)
		}
	}
}

func TestSplitPercent(t *testing.T) {
	cases := []struct {
		in, cmd, stdin string
		has            bool
	}{
		{"echo hi", "echo hi", "", false},
		{`date +\%Y`, "date +%Y", "", false},
		{"cat%line1%line2", "cat", "line1\nline2", true},
		{"cat%", "cat", "", true},
		{`cat%a\%b%c`, "cat", "a%b\nc", true},
		{`echo \\%x`, `echo \\`, "x", true}, // the first backslash escapes the second, so % is live
		{`echo \x`, `echo \x`, "", false},
		{`cat%a\b`, "cat", `a\b`, true},
		{`cat%a\`, "cat", `a\`, true},
		{`cat%a\\%b`, "cat", `a\%b`, true}, // cronie: the second backslash re-arms the escape
	}
	for _, tc := range cases {
		cmd, stdin, has := splitPercent(tc.in)
		if cmd != tc.cmd || stdin != tc.stdin || has != tc.has {
			t.Errorf("splitPercent(%q) = %q, %q, %v; want %q, %q, %v", tc.in, cmd, stdin, has, tc.cmd, tc.stdin, tc.has)
		}
	}
}

func TestParseAnnotation(t *testing.T) {
	cases := []struct {
		in       string
		pairs    [][2]string
		problems int
	}{
		{" name=a retries=3", [][2]string{{"name", "a"}, {"retries", "3"}}, 0},
		{` expect.stdout~="OK done" alert=slack:#ops`, [][2]string{{"expect.stdout~", "OK done"}, {"alert", "slack:#ops"}}, 0},
		{` msg="say \"hi\" \\o/"`, [][2]string{{"msg", `say "hi" \o/`}}, 0},
		{` a='x y'`, [][2]string{{"a", "x y"}}, 0},
		{` a="open`, [][2]string{{"a", "open"}}, 1},
		{` bare a=1 =2`, [][2]string{{"a", "1"}}, 2},
		{` k=`, [][2]string{{"k", ""}}, 0},
		{"", nil, 0},
	}
	for _, tc := range cases {
		pairs, problems := parseAnnotation(tc.in)
		if !reflect.DeepEqual(pairs, tc.pairs) || len(problems) != tc.problems {
			t.Errorf("parseAnnotation(%q) = %v, %v; want %v with %d problems", tc.in, pairs, problems, tc.pairs, tc.problems)
		}
	}
}

func TestKindForPath(t *testing.T) {
	cases := map[string]Kind{
		"/etc/crontab": System, "/etc/cron.d/backup": System, "/etc/cron.d/../crontab": System,
		"/var/spool/cron/crontabs/alice": User, "crontab": User, "/etc/cron.d": User, "/etc/cron.daily/x": User,
	}
	for p, want := range cases {
		if got := KindForPath(p); got != want {
			t.Errorf("KindForPath(%q) = %v, want %v", p, got, want)
		}
	}
}

func FuzzParse(f *testing.F) {
	for _, name := range []string{"user.crontab", "system.crontab", "invalid.crontab", "no-newline.crontab", "seconds.crontab"} {
		if b, err := os.ReadFile(filepath.Join("..", "..", "testdata", "crontab", name)); err == nil {
			f.Add(string(b), false)
			f.Add(string(b), true)
		}
	}
	f.Add("# tick: a=\"\\\n-\n\"\n%\\", false)
	f.Fuzz(func(t *testing.T, in string, system bool) {
		kind := User
		if system {
			kind = System
		}
		file, diags, err := Parse(strings.NewReader(in), "fuzz", kind)
		if err != nil {
			t.Fatal(err)
		}
		for _, d := range diags {
			if d.Line < 1 || d.Message == "" {
				t.Fatalf("bad diagnostic %+v", d)
			}
		}
		for _, e := range file.Entries {
			if e.Line < 1 || e.Schedule == "" || e.Command == "" {
				t.Fatalf("bad entry %+v", e)
			}
			if system && e.User == "" {
				t.Fatalf("system entry without user: %+v", e)
			}
			if _, err := e.Expr(time.UTC); err != nil && !e.Reboot && e.Timezone == "" {
				t.Fatalf("accepted schedule %q does not parse: %v", e.Schedule, err)
			}
		}
	})
}
