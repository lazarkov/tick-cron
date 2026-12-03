//go:build unix

package executor

import (
	"errors"
	"fmt"
	"os"
	"os/exec"
	"os/user"
	"strconv"
	"syscall"
)

func setProcessGroup(cmd *exec.Cmd) {
	if cmd.SysProcAttr == nil {
		cmd.SysProcAttr = &syscall.SysProcAttr{}
	}
	cmd.SysProcAttr.Setpgid = true
}

// signalGroup signals the job's whole process group, so grandchildren die with the shell.
func signalGroup(cmd *exec.Cmd, kill bool) {
	if cmd.Process == nil {
		return
	}
	sig := syscall.SIGTERM
	if kill {
		sig = syscall.SIGKILL
	}
	_ = syscall.Kill(-cmd.Process.Pid, sig)
}

// setUser arranges for cmd to run as name. Switching to another user requires root.
func setUser(cmd *exec.Cmd, name string) error {
	if name == "" {
		return nil
	}
	if cur, err := user.Current(); err == nil && cur.Username == name {
		return nil
	}
	u, err := user.Lookup(name)
	if err != nil {
		return fmt.Errorf("run as %q: %v", name, err)
	}
	if os.Geteuid() != 0 {
		return fmt.Errorf("run as %q: tick must run as root to switch users", name)
	}
	uid, _ := strconv.ParseUint(u.Uid, 10, 32)
	gid, _ := strconv.ParseUint(u.Gid, 10, 32)
	var groups []uint32
	if ids, err := u.GroupIds(); err == nil {
		for _, g := range ids {
			if n, err := strconv.ParseUint(g, 10, 32); err == nil {
				groups = append(groups, uint32(n))
			}
		}
	}
	if cmd.SysProcAttr == nil {
		cmd.SysProcAttr = &syscall.SysProcAttr{}
	}
	cmd.SysProcAttr.Credential = &syscall.Credential{Uid: uint32(uid), Gid: uint32(gid), Groups: groups}
	return nil
}

// exitInfo turns Wait's error into an exit code (128+N for signal N, as shells report it) and a reason.
func exitInfo(cmd *exec.Cmd, err error) (int, string) {
	ps := cmd.ProcessState
	if ps == nil {
		if err != nil {
			return -1, err.Error()
		}
		return -1, "no process state"
	}
	if ws, ok := ps.Sys().(syscall.WaitStatus); ok && ws.Signaled() {
		return 128 + int(ws.Signal()), "killed by signal " + ws.Signal().String()
	}
	code := ps.ExitCode()
	if code == 0 && err != nil {
		if errors.Is(err, exec.ErrWaitDelay) {
			// The shell exited 0 but a background child kept stdout/stderr open past WaitDelay.
			return 0, ""
		}
		return -1, err.Error()
	}
	if code != 0 {
		return code, fmt.Sprintf("exit status %d", code)
	}
	return 0, ""
}
