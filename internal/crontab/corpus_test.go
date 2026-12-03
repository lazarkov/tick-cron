package crontab

import (
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
	"testing"
	"time"

	"tick/internal/cronexpr"
)

// TestCorpus parses every public crontab sample in the corpus directory: $TICK_CORPUS,
// or planning/corpus/crontab at the repository root (git-ignored). It skips when the
// corpus is absent. Many samples are tutorials or prose, so the goal is no panics and
// sensible classification, not full acceptance.
func TestCorpus(t *testing.T) {
	dir := os.Getenv("TICK_CORPUS")
	if dir == "" {
		dir = filepath.Join("..", "..", "planning", "corpus", "crontab")
	}
	files, _ := filepath.Glob(filepath.Join(dir, "*.txt"))
	if len(files) == 0 {
		t.Skipf("no corpus in %s (set TICK_CORPUS)", dir)
	}

	var (
		filesWithEntries, entries, fiveField, sixField, keyword, reboot int
		withAnnotations, withTZ, withStdin, errorsN, warningsN          int
		userColumnHint                                                  int
		reasons                                                         = map[string]int{}
		warnReasons                                                     = map[string]int{}
		sixFieldFiles                                                   = map[string]bool{}
	)
	start := time.Date(2026, 12, 3, 0, 0, 0, 0, time.UTC)
	for _, path := range files {
		fh, err := os.Open(path)
		if err != nil {
			t.Fatal(err)
		}
		f, diags, err := Parse(fh, path, User)
		fh.Close()
		if err != nil {
			t.Fatalf("%s: %v", path, err)
		}
		if len(f.Entries) > 0 {
			filesWithEntries++
		}
		for _, e := range f.Entries {
			entries++
			switch {
			case e.Reboot:
				reboot++
			case strings.HasPrefix(e.Schedule, "@"):
				keyword++
			case e.Seconds:
				sixField++
				sixFieldFiles[path] = true
			default:
				fiveField++
			}
			if e.Annotations != nil {
				withAnnotations++
			}
			if e.Timezone != "" {
				withTZ++
			}
			if e.Stdin != "" {
				withStdin++
			}
			if w, _ := token(e.Command); w == "root" {
				userColumnHint++
			}
			s, err := e.Expr(time.UTC)
			if errors.Is(err, cronexpr.ErrReboot) {
				continue
			}
			if err != nil {
				if e.Timezone != "" {
					continue // unknown CRON_TZ, already diagnosed
				}
				t.Errorf("%s:%d: accepted schedule %q does not parse: %v", path, e.Line, e.Schedule, err)
				continue
			}
			if n := s.Next(start); !n.IsZero() && !n.After(start) {
				t.Errorf("%s:%d: Next not after start", path, e.Line)
			}
		}
		for _, d := range diags {
			if d.Severity == Error {
				errorsN++
				reasons[normalizeReason(d.Message)]++
			} else {
				warningsN++
				warnReasons[normalizeReason(d.Message)]++
			}
		}
	}

	t.Logf("corpus %s: %d files, %d with at least one entry", dir, len(files), filesWithEntries)
	t.Logf("entries parsed: %d (5-field %d, 6-field %d in %d files, @keyword %d, @reboot %d)",
		entries, fiveField, sixField, len(sixFieldFiles), keyword, reboot)
	t.Logf("entries with annotations %d, CRON_TZ/TZ %d, %%-stdin %d, command starting with \"root\" (system format) %d",
		withAnnotations, withTZ, withStdin, userColumnHint)
	t.Logf("diagnostics: %d errors, %d warnings", errorsN, warningsN)
	t.Logf("top rejection reasons:\n%s", top(reasons, 15))
	t.Logf("top warnings:\n%s", top(warnReasons, 8))

	// 06-evidence.md measured ~1,901 standard job lines; a big drop means a regression.
	if fiveField+keyword+reboot < 1500 {
		t.Errorf("only %d 5-field/@keyword entries parsed; expected roughly 1,900", fiveField+keyword+reboot)
	}
}

var (
	quotedRe = regexp.MustCompile(`"(?:[^"\\]|\\.)*"`)
	digitsRe = regexp.MustCompile(`[0-9]+`)
)

func normalizeReason(msg string) string {
	return digitsRe.ReplaceAllString(quotedRe.ReplaceAllString(msg, `"…"`), "N")
}

func top(m map[string]int, n int) string {
	type kv struct {
		k string
		v int
	}
	var list []kv
	for k, v := range m {
		list = append(list, kv{k, v})
	}
	sort.Slice(list, func(i, j int) bool {
		if list[i].v != list[j].v {
			return list[i].v > list[j].v
		}
		return list[i].k < list[j].k
	})
	var b strings.Builder
	for i, e := range list {
		if i == n {
			break
		}
		fmt.Fprintf(&b, "  %6d  %s\n", e.v, e.k)
	}
	return b.String()
}
