package scheduler

import (
	"crypto/sha1"
	"encoding/hex"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"time"

	"tick/api"
	"tick/internal/assert"
	"tick/internal/executor"
)

// Options are the agent-side settings from a job's "# tick:" annotations.
type Options struct {
	Name    string
	Retries int
	Backoff time.Duration
	Timeout time.Duration
	Lock    bool // default true: no overlapping runs unless lock=false
	CatchUp bool // default false
	Expect  map[string]string
}

// controlPlaneKeys are annotation keys that are valid but handled by the control plane.
var controlPlaneKeys = func() map[string]bool {
	m := map[string]bool{}
	for _, k := range api.ControlPlaneAnnotationKeys {
		m[k] = true
	}
	return m
}()

// ParseOptions reads annotations. Bad values fall back to the default and produce a warning;
// unknown keys are warned about and otherwise ignored (never fatal).
func ParseOptions(ann map[string]string) (Options, []string) {
	o := Options{Lock: true}
	var warns []string
	keys := make([]string, 0, len(ann))
	for k := range ann {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	for _, k := range keys {
		v := strings.TrimSpace(ann[k])
		switch {
		case k == api.AnnotationName:
			o.Name = v
		case k == api.AnnotationRetries:
			n, err := strconv.Atoi(v)
			if err != nil || n < 0 || n > 100 {
				warns = append(warns, fmt.Sprintf("retries=%q: want a number 0-100; using 0", v))
				continue
			}
			o.Retries = n
		case k == api.AnnotationBackoff, k == api.AnnotationTimeout:
			d, err := assert.ParseDuration(v)
			if err != nil {
				warns = append(warns, fmt.Sprintf("%s=%q: %v; ignored", k, v, err))
				continue
			}
			if k == api.AnnotationBackoff {
				o.Backoff = d
			} else {
				o.Timeout = d
			}
		case k == api.AnnotationLock, k == api.AnnotationCatchUp:
			b, err := strconv.ParseBool(v)
			if err != nil {
				warns = append(warns, fmt.Sprintf("%s=%q: want true or false; ignored", k, v))
				continue
			}
			if k == api.AnnotationLock {
				o.Lock = b
			} else {
				o.CatchUp = b
			}
		case strings.HasPrefix(k, assert.Prefix):
			// collected below
		case controlPlaneKeys[k]:
		default:
			warns = append(warns, fmt.Sprintf("unknown annotation %q ignored", k))
		}
	}
	o.Expect = assert.Extract(ann)
	warns = append(warns, assert.Validate(o.Expect)...)
	return o, warns
}

// DeriveName gives an unnamed job a stable, readable name: the command's program name plus a
// short hash of user, schedule and command ("backup.sh-3f9a1c").
func DeriveName(user, schedule, command string) string {
	sum := sha1.Sum([]byte(user + "\x00" + schedule + "\x00" + command))
	return Program(command) + "-" + hex.EncodeToString(sum[:3])
}

// Program is the basename of the first real word of a shell command, skipping env
// assignments and common wrappers ("cd /x && ./run.sh" → "run.sh"). It returns "job" if none.
func Program(command string) string {
	fields := strings.FieldsFunc(command, func(r rune) bool {
		return r == ' ' || r == '\t' || r == ';' || r == '&' || r == '|' || r == '(' || r == ')'
	})
	skipNext := false
	for _, f := range fields {
		if skipNext {
			skipNext = false
			continue
		}
		switch {
		case strings.Contains(f, "=") && !strings.HasPrefix(f, "="):
			continue
		case f == "cd" || f == "-u" || f == "-g":
			skipNext = true
			continue
		case f == "sudo" || f == "env" || f == "nice" || f == "nohup" || f == "exec" || f == "time" ||
			f == "ionice" || f == "flock" || f == "timeout" || f == "bash" || f == "sh" || f == "-c" ||
			strings.HasPrefix(f, "-") || f == "[" || f == "test" || f == "true":
			continue
		}
		if _, err := strconv.ParseFloat(f, 64); err == nil {
			continue // "timeout 60 cmd", "nice -n 10"
		}
		name := filepath.Base(strings.Trim(f, `"'`))
		name = strings.Map(func(r rune) rune {
			if r >= 'a' && r <= 'z' || r >= 'A' && r <= 'Z' || r >= '0' && r <= '9' || r == '.' || r == '-' || r == '_' {
				return r
			}
			return -1
		}, name)
		if name != "" && name != "." {
			return name
		}
	}
	return "job"
}

// Apply copies options into an executor spec.
func (o Options) Apply(s executor.Spec) executor.Spec {
	s.Retries, s.Backoff, s.Timeout, s.Lock = o.Retries, o.Backoff, o.Timeout, o.Lock
	s.Expect = o.Expect
	return s
}

// RebootOnce returns a RunReboot func implementing cron's "@reboot runs once per boot":
// it compares the current boot ID with the one stored in stateFile and records it.
// If bootID fails (unsupported platform) @reboot jobs run on every scheduler start.
func RebootOnce(stateFile string, bootID func() (string, error)) func() bool {
	return func() bool {
		id, err := bootID()
		if err != nil || id == "" {
			return true
		}
		if b, err := os.ReadFile(stateFile); err == nil && strings.TrimSpace(string(b)) == id {
			return false
		}
		_ = os.MkdirAll(filepath.Dir(stateFile), 0o700)
		_ = os.WriteFile(stateFile, []byte(id+"\n"), 0o600)
		return true
	}
}

// LinuxBootID reads the kernel's per-boot random ID.
func LinuxBootID() (string, error) {
	b, err := os.ReadFile("/proc/sys/kernel/random/boot_id")
	return strings.TrimSpace(string(b)), err
}
