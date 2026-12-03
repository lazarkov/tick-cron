package doctor

import (
	"fmt"
	"io"
	"strings"
)

// Write prints the report for humans.
func (r *Report) Write(w io.Writer) {
	fmt.Fprintf(w, "tick doctor: %s\n\n", r.Command)
	fmt.Fprintf(w, "  %-6s shell=%s  dir=%s\n         PATH=%s\n", "cron", r.Cron.Shell, r.Cron.Dir, r.Cron.path())
	fmt.Fprintf(w, "  %-6s shell=%s  dir=%s\n         PATH=%s\n", "you", r.Shell.Shell, r.Shell.Dir, r.Shell.path())
	if len(r.Binaries) > 0 {
		fmt.Fprintln(w, "\ncommands:")
		for _, b := range r.Binaries {
			fmt.Fprintf(w, "  %-14s cron: %-32s you: %s\n", b.Word, describe(b.Cron), describe(b.Shell))
		}
	}
	if r.CronRun != nil && r.ShellRun != nil {
		fmt.Fprintln(w, "\nruns:")
		for _, x := range []struct {
			name string
			st   string
			exit int
			dur  string
		}{
			{"cron", string(r.CronRun.Status), r.CronRun.ExitCode, r.CronRun.Finished.Sub(r.CronRun.Started).Round(1e6).String()},
			{"you", string(r.ShellRun.Status), r.ShellRun.ExitCode, r.ShellRun.Finished.Sub(r.ShellRun.Started).Round(1e6).String()},
		} {
			fmt.Fprintf(w, "  %-6s %-10s exit %-4d %s\n", x.name, x.st, x.exit, x.dur)
		}
	}

	fmt.Fprintln(w)
	if len(r.Findings) == 0 {
		fmt.Fprintln(w, "No differences found that would break this command under cron.")
		return
	}
	for _, f := range r.Findings {
		mark := map[Severity]string{Problem: "PROBLEM", Warning: "WARNING", Info: "info"}[f.Severity]
		fmt.Fprintf(w, "%-8s %s\n", mark, f.Title)
		if f.Detail != "" {
			fmt.Fprintln(w, indent(f.Detail, "         "))
		}
		if f.Fix != "" {
			fmt.Fprintln(w, indent("fix: "+f.Fix, "         "))
		}
	}
	if n := r.Problems(); n > 0 {
		fmt.Fprintf(w, "\n%d problem(s) found.\n", n)
	} else {
		fmt.Fprintln(w, "\nNo blocking problems found.")
	}
}

func describe(r Resolution) string {
	s := r.Path
	if s == "" {
		s = "-"
	}
	if r.Problem != "" {
		s += " (" + r.Problem + ")"
	}
	if r.Shebang != "" && !r.InterpOK {
		s += " (interpreter missing)"
	}
	return s
}

func indent(s, prefix string) string {
	lines := strings.Split(strings.TrimRight(s, "\n"), "\n")
	for i := range lines {
		lines[i] = prefix + lines[i]
	}
	return strings.Join(lines, "\n")
}
