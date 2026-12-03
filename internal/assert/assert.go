// Package assert evaluates "# tick: expect.*" output assertions after a run, so a job that
// exits 0 but leaves a zero-byte backup is recorded as failed.
//
// Supported keys (values as written in the annotation, surrounding quotes stripped):
//
//	expect.file=GLOB       at least one file matches GLOB (the newest match is the "artifact")
//	expect.newer=DURATION  the newest match was modified within DURATION of the check (25h, 90m, 2d)
//	expect.minsize=SIZE    the newest match is at least SIZE (1MB, 512KiB, 10k, 100)
//	expect.stdout~=REGEX   the captured stdout tail matches REGEX
//	expect.exit=CODES      the exit code is one of CODES (comma-separated); replaces the default "0 = ok"
//
// expect.newer and expect.minsize require expect.file.
package assert

import (
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"time"

	"tick/api"
)

// Prefix is the annotation prefix for assertion keys.
const Prefix = "expect."

// Canonical assertion keys, in evaluation order.
const (
	KeyExit    = "expect.exit"
	KeyFile    = "expect.file"
	KeyNewer   = "expect.newer"
	KeyMinSize = "expect.minsize"
	KeyStdout  = "expect.stdout~"
)

var order = []string{KeyExit, KeyFile, KeyNewer, KeyMinSize, KeyStdout}

// Keys returns the canonical assertion keys, in evaluation order.
func Keys() []string { return append([]string(nil), order...) }

// KeyAliases are annotation spellings Extract normalizes to a canonical key.
// ("expect.stdout=OK" means the same as "expect.stdout~=OK").
var KeyAliases = map[string]string{"expect.stdout": KeyStdout, "expect.stdout~=": KeyStdout}

// Extract returns the expect.* keys of an annotation map, with keys normalized
// (so "expect.stdout" becomes "expect.stdout~", see KeyAliases) and quotes stripped.
// It returns nil if there are none.
func Extract(annotations map[string]string) map[string]string {
	var out map[string]string
	for k, v := range annotations {
		if !strings.HasPrefix(k, Prefix) {
			continue
		}
		if out == nil {
			out = map[string]string{}
		}
		out[normalizeKey(k)] = unquote(v)
	}
	return out
}

func normalizeKey(k string) string {
	if c, ok := KeyAliases[k]; ok {
		return c
	}
	return k
}

func unquote(v string) string {
	v = strings.TrimSpace(v)
	if len(v) >= 2 && (v[0] == '"' && v[len(v)-1] == '"' || v[0] == '\'' && v[len(v)-1] == '\'') {
		return v[1 : len(v)-1]
	}
	return v
}

// Validate checks expect.* keys without running anything and returns one warning per problem
// (unknown key, unparsable value, missing expect.file). It never fails hard.
func Validate(expect map[string]string) []string {
	var warns []string
	expect = Extract(expect)
	keys := sortedKeys(expect)
	for _, k := range keys {
		v := expect[k]
		var err error
		switch k {
		case KeyExit:
			_, err = parseCodes(v)
		case KeyFile:
			_, err = filepath.Match(v, "")
		case KeyNewer:
			_, err = ParseDuration(v)
		case KeyMinSize:
			_, err = ParseSize(v)
		case KeyStdout:
			_, err = regexp.Compile(v)
		default:
			warns = append(warns, fmt.Sprintf("unknown assertion %q (known: %s)", k, strings.Join(order, ", ")))
			continue
		}
		if err != nil {
			warns = append(warns, fmt.Sprintf("%s=%q: %v", k, v, err))
		}
	}
	if _, ok := expect[KeyFile]; !ok {
		for _, k := range []string{KeyNewer, KeyMinSize} {
			if _, has := expect[k]; has {
				warns = append(warns, k+" needs expect.file to say which file to check")
			}
		}
	}
	return warns
}

// Evaluate runs every known assertion in expect against r. now is the reference time for expect.newer.
// Unknown keys are ignored (Validate reports them). Results are in a stable order.
func Evaluate(expect map[string]string, r api.Run, now time.Time) []api.AssertionResult {
	expect = Extract(expect)
	var res []api.AssertionResult
	var artifact os.FileInfo
	var artifactPath string
	fileErr := ""
	if pattern, ok := expect[KeyFile]; ok {
		artifactPath, artifact, fileErr = newestMatch(pattern)
	}
	for _, k := range order {
		v, ok := expect[k]
		if !ok {
			continue
		}
		ar := api.AssertionResult{Key: k}
		switch k {
		case KeyExit:
			codes, err := parseCodes(v)
			if err != nil {
				ar.Detail = "bad value: " + err.Error()
				break
			}
			for _, c := range codes {
				if c == r.ExitCode {
					ar.OK = true
				}
			}
			ar.Detail = fmt.Sprintf("exit code %d, expected %s", r.ExitCode, v)
		case KeyFile:
			if fileErr != "" {
				ar.Detail = fileErr
			} else {
				ar.OK = true
				ar.Detail = fmt.Sprintf("%s (%d bytes, modified %s)", artifactPath, artifact.Size(), artifact.ModTime().Format(time.RFC3339))
			}
		case KeyNewer:
			d, err := ParseDuration(v)
			switch {
			case err != nil:
				ar.Detail = "bad value: " + err.Error()
			case artifact == nil:
				ar.Detail = noArtifact(expect, fileErr)
			default:
				age := now.Sub(artifact.ModTime())
				ar.OK = age <= d
				ar.Detail = fmt.Sprintf("%s is %s old, limit %s", artifactPath, roundAge(age), v)
			}
		case KeyMinSize:
			min, err := ParseSize(v)
			switch {
			case err != nil:
				ar.Detail = "bad value: " + err.Error()
			case artifact == nil:
				ar.Detail = noArtifact(expect, fileErr)
			default:
				ar.OK = artifact.Size() >= min
				ar.Detail = fmt.Sprintf("%s is %d bytes, minimum %s (%d bytes)", artifactPath, artifact.Size(), v, min)
			}
		case KeyStdout:
			re, err := regexp.Compile(v)
			if err != nil {
				ar.Detail = "bad regex: " + err.Error()
				break
			}
			ar.OK = re.MatchString(r.StdoutTail)
			if ar.OK {
				ar.Detail = fmt.Sprintf("stdout matches %q", v)
			} else {
				ar.Detail = fmt.Sprintf("stdout does not match %q", v)
			}
		}
		res = append(res, ar)
	}
	return res
}

// Apply evaluates the assertions and folds them into r: results go into r.Assertions, and any
// failure turns the status into failed with a reason. If expect.exit is present and matches,
// a non-zero exit counts as success. Runs that did not complete (skipped, timed out, observed)
// are left alone.
func Apply(r *api.Run, expect map[string]string, now time.Time) {
	expect = Extract(expect)
	if len(expect) == 0 || (r.Status != api.RunSucceeded && r.Status != api.RunFailed) {
		return
	}
	// A failure that is not about the exit code (e.g. could not start, canceled) is kept as is.
	exitFailure := r.Status == api.RunFailed && strings.HasPrefix(r.Reason, "exit status")
	if r.Status == api.RunFailed && !exitFailure {
		return
	}
	results := Evaluate(expect, *r, now)
	r.Assertions = append(r.Assertions, results...)
	var failed []string
	for _, a := range results {
		if !a.OK {
			failed = append(failed, a.Key+": "+a.Detail)
		}
	}
	_, exitExpected := expect[KeyExit]
	switch {
	case len(failed) > 0:
		r.Status = api.RunFailed
		msg := "assertion failed: " + strings.Join(failed, "; ")
		if exitFailure && !exitExpected {
			msg = r.Reason + "; " + msg
		}
		r.Reason = msg
	case exitFailure && exitExpected:
		// expect.exit matched a non-zero code: that's the job's notion of success.
		r.Status = api.RunSucceeded
		r.Reason = ""
	}
}

func noArtifact(expect map[string]string, fileErr string) string {
	if _, ok := expect[KeyFile]; !ok {
		return "needs expect.file to say which file to check"
	}
	return "no file to check: " + fileErr
}

func newestMatch(pattern string) (string, os.FileInfo, string) {
	matches, err := filepath.Glob(pattern)
	if err != nil {
		return "", nil, fmt.Sprintf("bad glob %q: %v", pattern, err)
	}
	var best string
	var bestInfo os.FileInfo
	for _, m := range matches {
		fi, err := os.Stat(m)
		if err != nil || fi.IsDir() {
			continue
		}
		if bestInfo == nil || fi.ModTime().After(bestInfo.ModTime()) {
			best, bestInfo = m, fi
		}
	}
	if bestInfo == nil {
		return "", nil, fmt.Sprintf("no file matches %s", pattern)
	}
	return best, bestInfo, ""
}

func roundAge(d time.Duration) time.Duration {
	if d > time.Minute {
		return d.Round(time.Minute)
	}
	return d.Round(time.Second)
}

func parseCodes(v string) ([]int, error) {
	var out []int
	for _, p := range strings.Split(v, ",") {
		p = strings.TrimSpace(p)
		n, err := strconv.Atoi(p)
		if err != nil || n < 0 || n > 255 {
			return nil, fmt.Errorf("exit code %q is not a number 0-255", p)
		}
		out = append(out, n)
	}
	return out, nil
}

// ParseDuration parses Go durations plus a "d" (24h) unit: "25h", "90m", "2d", "1d12h".
func ParseDuration(s string) (time.Duration, error) {
	s = strings.TrimSpace(s)
	if s == "" {
		return 0, fmt.Errorf("empty duration")
	}
	var days time.Duration
	if i := strings.IndexByte(s, 'd'); i > 0 {
		n, err := strconv.ParseFloat(s[:i], 64)
		if err != nil {
			return 0, fmt.Errorf("bad duration %q", s)
		}
		days = time.Duration(n * float64(24*time.Hour))
		s = s[i+1:]
		if s == "" {
			return days, nil
		}
	}
	d, err := time.ParseDuration(s)
	if err != nil {
		return 0, fmt.Errorf("bad duration %q (use e.g. 30s, 15m, 25h, 2d)", s)
	}
	if d+days < 0 {
		return 0, fmt.Errorf("negative duration %q", s)
	}
	return d + days, nil
}

var sizeUnits = map[string]int64{
	"": 1, "b": 1,
	"k": 1 << 10, "kib": 1 << 10, "kb": 1000,
	"m": 1 << 20, "mib": 1 << 20, "mb": 1000 * 1000,
	"g": 1 << 30, "gib": 1 << 30, "gb": 1000 * 1000 * 1000,
	"t": 1 << 40, "tib": 1 << 40, "tb": 1000 * 1000 * 1000 * 1000,
}

// ParseSize parses a byte size: "100", "10k", "1MB" (SI, 1000-based), "512KiB" (binary).
// Single-letter units (k, M, G, T) are binary. Units are case-insensitive.
func ParseSize(s string) (int64, error) {
	s = strings.TrimSpace(s)
	i := 0
	for i < len(s) && (s[i] >= '0' && s[i] <= '9' || s[i] == '.') {
		i++
	}
	if i == 0 {
		return 0, fmt.Errorf("bad size %q (use e.g. 1MB, 512KiB, 100)", s)
	}
	n, err := strconv.ParseFloat(s[:i], 64)
	if err != nil {
		return 0, fmt.Errorf("bad size %q", s)
	}
	mult, ok := sizeUnits[strings.ToLower(strings.TrimSpace(s[i:]))]
	if !ok {
		return 0, fmt.Errorf("unknown size unit in %q (use B, KB, MB, GB, KiB, MiB, GiB)", s)
	}
	return int64(n * float64(mult)), nil
}

func sortedKeys(m map[string]string) []string {
	keys := make([]string, 0, len(m))
	for k := range m {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	return keys
}
