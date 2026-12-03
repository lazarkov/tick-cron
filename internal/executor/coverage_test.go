//go:build unix

package executor

import (
	"context"
	"errors"
	"os"
	"os/exec"
	"os/user"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"tick/api"
)

func TestAccounts(t *testing.T) {
	cur := CurrentAccount()
	if cur.Name == "" {
		t.Fatal("CurrentAccount has no name")
	}
	got, err := LookupAccount(cur.Name)
	if err != nil || got.Name != cur.Name || got.Home == "" {
		t.Fatalf("LookupAccount(%q) = %+v, %v", cur.Name, got, err)
	}
	if _, err := LookupAccount("no-such-user-tick-xyz"); err == nil {
		t.Fatal("LookupAccount of unknown user succeeded")
	}
}

func TestSetUser(t *testing.T) {
	cur, err := user.Current()
	if err != nil {
		t.Skip(err)
	}
	for _, name := range []string{"", cur.Username} {
		cmd := exec.Command("true")
		if err := setUser(cmd, name); err != nil || (cmd.SysProcAttr != nil && cmd.SysProcAttr.Credential != nil) {
			t.Errorf("setUser(%q) = %v, attr %+v", name, err, cmd.SysProcAttr)
		}
	}
	if err := setUser(exec.Command("true"), "no-such-user-tick-xyz"); err == nil || !strings.Contains(err.Error(), "run as") {
		t.Errorf("unknown user: %v", err)
	}
	other := "root"
	if cur.Username == "root" {
		other = "nobody"
	}
	if _, err := user.Lookup(other); err != nil {
		t.Skip("no second account to switch to")
	}
	cmd := exec.Command("true")
	err = setUser(cmd, other)
	if os.Geteuid() != 0 {
		if err == nil || !strings.Contains(err.Error(), "must run as root") {
			t.Errorf("non-root switch to %s: %v", other, err)
		}
		return
	}
	if err != nil || cmd.SysProcAttr == nil || cmd.SysProcAttr.Credential == nil {
		t.Errorf("root switch to %s: %v", other, err)
	}
}

func TestRunAsUnknownUserFails(t *testing.T) {
	s := testSpec(t, "echo never")
	s.User = "no-such-user-tick-xyz"
	r := (&Local{}).Run(context.Background(), s, time.Now())
	checkFilled(t, r)
	if r.Status != api.RunFailed || r.ExitCode != -1 || !strings.Contains(r.Reason, "run as") {
		t.Fatalf("got %s %d %q", r.Status, r.ExitCode, r.Reason)
	}
}

func TestWithDefaults(t *testing.T) {
	s := withDefaults(Spec{})
	if s.Env == nil || s.Env["PATH"] != CronPath {
		t.Errorf("Env = %v", s.Env)
	}
	if s.Shell != CronShell || s.MaxOutput != DefaultMaxOutput || s.LockDir == "" {
		t.Errorf("defaults = shell %q max %d lockdir %q", s.Shell, s.MaxOutput, s.LockDir)
	}
	// An env without SHELL or HOME falls back to /bin/sh and /.
	s = withDefaults(Spec{Env: map[string]string{"PATH": CronPath}})
	if s.Shell != "/bin/sh" || s.Dir != "/" {
		t.Errorf("bare env: shell %q dir %q", s.Shell, s.Dir)
	}
	// Explicit values are kept.
	s = withDefaults(Spec{Env: map[string]string{"SHELL": "/bin/bash", "HOME": "/tmp"}, MaxOutput: 7, LockDir: "/x"})
	if s.Shell != "/bin/bash" || s.Dir != "/tmp" || s.MaxOutput != 7 || s.LockDir != "/x" {
		t.Errorf("explicit: %+v", s)
	}
}

func TestRunWithBareEnvironment(t *testing.T) {
	r := (&Local{}).Run(context.Background(), Spec{JobID: "bare", Command: "pwd", Env: map[string]string{"PATH": CronPath}, LockDir: t.TempDir()}, time.Now())
	if r.Status != api.RunSucceeded || strings.TrimSpace(r.StdoutTail) != "/" {
		t.Fatalf("got %s %q (%s)", r.Status, r.StdoutTail, r.Reason)
	}
}

func TestInjectedClock(t *testing.T) {
	at := time.Date(2030, 1, 1, 0, 0, 0, 0, time.UTC)
	l := &Local{Now: func() time.Time { return at }, Host: "h"}
	r := l.Run(context.Background(), testSpec(t, "true"), at)
	if !r.Started.Equal(at) || !r.Finished.Equal(at) || r.Host != "h" {
		t.Fatalf("run = %+v", r)
	}
}

func TestDefaultSleep(t *testing.T) {
	l := &Local{}
	if err := l.sleep(context.Background(), time.Millisecond); err != nil {
		t.Errorf("sleep = %v", err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if err := l.sleep(ctx, time.Hour); !errors.Is(err, context.Canceled) {
		t.Errorf("canceled sleep = %v", err)
	}
}

func TestLockDirUnusable(t *testing.T) {
	s := testSpec(t, "true")
	file := filepath.Join(t.TempDir(), "file")
	if err := os.WriteFile(file, nil, 0o600); err != nil {
		t.Fatal(err)
	}
	s.Lock = true
	s.LockDir = filepath.Join(file, "locks") // a path under a regular file
	r := (&Local{}).Run(context.Background(), s, time.Now())
	checkFilled(t, r)
	if r.Status != api.RunFailed || !strings.HasPrefix(r.Reason, "lock: ") {
		t.Fatalf("got %s %q", r.Status, r.Reason)
	}
}

func TestLockPathLongID(t *testing.T) {
	long := strings.Repeat("a/b", 50)
	p := LockPath("/d", long)
	base := filepath.Base(p)
	if len(base) != 64+1+8+len(".lock") || strings.ContainsRune(base[:64], '/') {
		t.Fatalf("LockPath = %q", p)
	}
	if LockPath("/d", long+"x") == p {
		t.Fatal("distinct long IDs collide")
	}
}

func TestLastLine(t *testing.T) {
	long := strings.Repeat("x", 300)
	for _, tc := range []struct{ in, want string }{
		{"", ""},
		{"one\ntwo\n\n", "two"},
		{"  solo  ", "solo"},
		{"a\n" + long, strings.Repeat("x", 200) + "…"},
	} {
		if got := lastLine(tc.in); got != tc.want {
			t.Errorf("lastLine(%.20q) = %.20q, want %.20q", tc.in, got, tc.want)
		}
	}
}

func TestExitInfoWithoutProcessState(t *testing.T) {
	cmd := exec.Command("true")
	if code, why := exitInfo(cmd, errors.New("boom")); code != -1 || why != "boom" {
		t.Errorf("with err: %d %q", code, why)
	}
	if code, why := exitInfo(cmd, nil); code != -1 || why != "no process state" {
		t.Errorf("without err: %d %q", code, why)
	}
	signalGroup(cmd, true) // no process: must not panic
}

func TestExitInfoZeroWithError(t *testing.T) {
	cmd := exec.Command("true")
	if err := cmd.Run(); err != nil {
		t.Fatal(err)
	}
	if code, why := exitInfo(cmd, errors.New("copy failed")); code != -1 || why != "copy failed" {
		t.Errorf("got %d %q", code, why)
	}
	if code, why := exitInfo(cmd, exec.ErrWaitDelay); code != 0 || why != "" {
		t.Errorf("wait delay: %d %q", code, why)
	}
}

func TestNewTailDefault(t *testing.T) {
	tl := NewTail(0)
	big := strings.Repeat("y", DefaultMaxOutput+10)
	tl.Write([]byte(big))
	if len(tl.Bytes()) != DefaultMaxOutput || tl.Dropped() != 10 {
		t.Fatalf("len %d dropped %d", len(tl.Bytes()), tl.Dropped())
	}
}
