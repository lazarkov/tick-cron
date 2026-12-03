package controlplane

import (
	"errors"
	"strings"
	"testing"
	"time"
)

// skipIfCronexprStub skips while internal/cronexpr is still the bootstrap stub (merged from feat/core later).
func skipIfCronexprStub(t *testing.T) {
	t.Helper()
	if _, err := (CronScheduler{}).Next("* * * * *", "", t0); err != nil && strings.Contains(err.Error(), "not implemented") {
		t.Skip("internal/cronexpr not implemented on this branch")
	}
}

func TestCronSchedulerBadTimezone(t *testing.T) {
	if _, err := (CronScheduler{}).Next("* * * * *", "Mars/Olympus", t0); err == nil || !strings.Contains(err.Error(), "Mars/Olympus") {
		t.Fatalf("err = %v", err)
	}
}

func TestCronSchedulerWithCronexpr(t *testing.T) {
	skipIfCronexprStub(t)
	cs := CronScheduler{}
	next, err := cs.Next("0 2 * * *", "", time.Date(2026, 3, 1, 3, 0, 0, 0, time.UTC))
	if err != nil || !next.Equal(time.Date(2026, 3, 2, 2, 0, 0, 0, time.UTC)) {
		t.Fatalf("next = %v, %v", next, err)
	}
	next, err = cs.Next("0 2 * * *", "Europe/Berlin", time.Date(2026, 3, 1, 3, 0, 0, 0, time.UTC))
	if err != nil || !next.Equal(time.Date(2026, 3, 2, 1, 0, 0, 0, time.UTC)) {
		t.Fatalf("Berlin next = %v, %v", next, err)
	}
	if _, err := cs.Next("@reboot", "", t0); !errors.Is(err, ErrNoSchedule) {
		t.Fatalf("@reboot err = %v", err)
	}
	if _, err := cs.Next("61 * * * *", "", t0); err == nil {
		t.Fatal("invalid expression accepted")
	}
}
