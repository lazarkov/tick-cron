package executor

import (
	"os"
	"os/user"
	"sort"
	"strings"
)

// CronPath is the PATH cronie and vixie cron give jobs (_PATH_DEFPATH).
const CronPath = "/usr/bin:/bin"

// CronShell is the shell cron uses unless the crontab sets SHELL=.
const CronShell = "/bin/sh"

// Account is the identity a job runs as.
type Account struct {
	Name string // login name
	Home string // home directory
}

// CurrentAccount describes the user running this process, falling back to $USER/$HOME.
func CurrentAccount() Account {
	if u, err := user.Current(); err == nil {
		return Account{Name: u.Username, Home: u.HomeDir}
	}
	name := os.Getenv("USER")
	if name == "" {
		name = os.Getenv("LOGNAME")
	}
	return Account{Name: name, Home: os.Getenv("HOME")}
}

// LookupAccount resolves a login name to an Account.
func LookupAccount(name string) (Account, error) {
	u, err := user.Lookup(name)
	if err != nil {
		return Account{}, err
	}
	return Account{Name: u.Username, Home: u.HomeDir}, nil
}

// CronEnv builds the environment cronie gives a job: SHELL=/bin/sh, PATH=/usr/bin:/bin,
// HOME, LOGNAME and USER of the account, then the crontab's env lines (entry) on top.
// As in cronie, LOGNAME and USER always name the account and cannot be overridden.
// Nothing from the calling process's environment leaks in.
func CronEnv(acct Account, entry map[string]string) map[string]string {
	env := map[string]string{
		"SHELL": CronShell,
		"PATH":  CronPath,
	}
	if acct.Home != "" {
		env["HOME"] = acct.Home
	}
	for k, v := range entry {
		env[k] = v
	}
	if acct.Name != "" {
		env["LOGNAME"] = acct.Name
		env["USER"] = acct.Name
	}
	return env
}

// EnvList turns an env map into sorted "K=V" pairs for exec.Cmd.
func EnvList(env map[string]string) []string {
	out := make([]string, 0, len(env))
	for k, v := range env {
		out = append(out, k+"="+v)
	}
	sort.Strings(out)
	return out
}

// EnvMap parses "K=V" pairs (as from os.Environ) into a map; later duplicates win.
func EnvMap(pairs []string) map[string]string {
	env := make(map[string]string, len(pairs))
	for _, p := range pairs {
		if k, v, ok := strings.Cut(p, "="); ok && k != "" {
			env[k] = v
		}
	}
	return env
}
