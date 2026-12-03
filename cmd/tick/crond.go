package main

import (
	"bytes"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
)

// process is one entry of the process table.
type process struct {
	PID  int
	Name string // executable name (basename)
}

// cronDaemons are the process names of cron implementations tick run replaces.
var cronDaemons = map[string]bool{"cron": true, "crond": true, "cronie": true, "fcron": true, "dcron": true}

// findCronDaemons returns the running cron daemons, ignoring this process.
func findCronDaemons(procs []process, self int) []process {
	var out []process
	for _, p := range procs {
		if p.PID != self && cronDaemons[p.Name] {
			out = append(out, p)
		}
	}
	return out
}

// warnIfCronRunning warns (best effort) when crond runs next to tick run: every job would run twice.
func warnIfCronRunning(list func() ([]process, error), logf func(string, ...any)) {
	if list == nil {
		return
	}
	procs, err := list()
	if err != nil {
		return // best effort: no process table, no warning
	}
	found := findCronDaemons(procs, os.Getpid())
	if len(found) == 0 {
		return
	}
	var desc []string
	for _, p := range found {
		desc = append(desc, p.Name+" (pid "+strconv.Itoa(p.PID)+")")
	}
	logf("warning: %s is running: every job in a crontab both read will run twice. "+
		"Stop and disable it (e.g. systemctl disable --now cron), or keep crond and use \"tick exec\" / \"tick shadow\" instead",
		strings.Join(desc, ", "))
}

// listProcesses reads /proc where it exists, else asks ps.
func listProcesses() ([]process, error) {
	if procs, err := procProcesses("/proc"); err == nil {
		return procs, nil
	}
	out, err := exec.Command("ps", "-A", "-o", "pid=", "-o", "comm=").Output()
	if err != nil {
		return nil, err
	}
	return parsePS(out), nil
}

// procProcesses lists processes from a Linux-style /proc.
func procProcesses(root string) ([]process, error) {
	ents, err := os.ReadDir(root)
	if err != nil {
		return nil, err
	}
	var out []process
	seen := false
	for _, e := range ents {
		pid, err := strconv.Atoi(e.Name())
		if err != nil || !e.IsDir() {
			continue
		}
		seen = true
		b, err := os.ReadFile(filepath.Join(root, e.Name(), "comm"))
		if err != nil {
			continue // exited meanwhile, or not ours to read
		}
		out = append(out, process{PID: pid, Name: strings.TrimSpace(string(b))})
	}
	if !seen {
		return nil, os.ErrNotExist
	}
	return out, nil
}

// parsePS parses "ps -o pid= -o comm=" output; comm may be a full path (macOS, BSD).
func parsePS(out []byte) []process {
	var procs []process
	for _, line := range bytes.Split(out, []byte("\n")) {
		f := strings.Fields(string(line))
		if len(f) < 2 {
			continue
		}
		pid, err := strconv.Atoi(f[0])
		if err != nil {
			continue
		}
		procs = append(procs, process{PID: pid, Name: filepath.Base(strings.Join(f[1:], " "))})
	}
	return procs
}
