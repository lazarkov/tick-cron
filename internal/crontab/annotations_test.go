package crontab_test

// Drift test: the keys the parser accepts silently (KnownAnnotationKeys) must be exactly the
// keys something actually consumes: scheduler.ParseOptions (agent), internal/assert
// (expect.*) or the control plane (alert=, late=, ping=, timeout=).

import (
	"reflect"
	"sort"
	"strings"
	"testing"
	"time"

	"tick/api"
	"tick/controlplane"
	"tick/internal/assert"
	"tick/internal/crontab"
	"tick/internal/scheduler"
)

// samples holds a valid value for every known key. Adding a key to KnownAnnotationKeys
// without a sample (and a consumer) fails TestAnnotationKeysHaveConsumers.
var samples = map[string]string{
	"name":            "nightly-db",
	"retries":         "3",
	"backoff":         "30s",
	"timeout":         "2h",
	"lock":            "false",
	"catchup":         "true",
	"alert":           "slack:#ops",
	"late":            "15m",
	"ping":            "p-123",
	"expect.exit":     "0,1",
	"expect.file":     "/backups/db-*.sql.gz",
	"expect.newer":    "25h",
	"expect.minsize":  "1MB",
	"expect.stdout~":  "OK",
	"expect.stdout":   "OK",
	"expect.stdout~=": "OK",
}

// agentConsumes: ParseOptions accepts the key without a warning and it changes the options.
func agentConsumes(t *testing.T, k, v string) bool {
	t.Helper()
	def, _ := scheduler.ParseOptions(nil)
	o, warns := scheduler.ParseOptions(map[string]string{k: v})
	if len(warns) > 0 && !strings.HasPrefix(k, assert.Prefix) {
		t.Errorf("ParseOptions(%s=%s) warns %q", k, v, warns)
	}
	return !reflect.DeepEqual(def, o)
}

// assertConsumes: package assert validates the key and evaluates it.
func assertConsumes(k, v string) bool {
	ann := map[string]string{k: v}
	if len(assert.Extract(ann)) == 0 {
		return false
	}
	if k == assert.KeyNewer || k == assert.KeyMinSize {
		ann[assert.KeyFile] = "/nonexistent-*"
	}
	for _, w := range assert.Validate(ann) {
		if strings.Contains(w, "unknown assertion") {
			return false
		}
	}
	c := canonical(k)
	for _, r := range assert.Evaluate(ann, api.Run{Status: api.RunSucceeded}, time.Now()) {
		if r.Key == c {
			return true
		}
	}
	return false
}

func canonical(k string) string {
	for c := range assert.Extract(map[string]string{k: "x"}) {
		return c
	}
	return k
}

// controlPlaneConsumes: the key changes a control-plane decision.
func controlPlaneConsumes(t *testing.T, k, v string) bool {
	t.Helper()
	store := controlplane.NewMemStore(nil)
	eng := controlplane.NewEngine(controlplane.EngineConfig{Store: store, Scheduler: controlplane.CronScheduler{}})
	plain := api.JobSpec{ID: "j", Host: "h", Schedule: "0 * * * *"}
	with := plain
	with.Annotations = map[string]string{k: v}

	if eng.Grace(with) != eng.Grace(plain) {
		return true
	}
	d1, _, ok1, _ := eng.LongRunThreshold(plain)
	d2, _, ok2, _ := eng.LongRunThreshold(with)
	if ok1 != ok2 || d1 != d2 {
		return true
	}
	r := &controlplane.Router{Default: "webhook"}
	if !reflect.DeepEqual(r.Routes(plain), r.Routes(with)) {
		return true
	}
	if _, err := store.UpsertJobsDiff("h", []api.JobSpec{with}, time.Now()); err != nil {
		t.Fatal(err)
	}
	if _, ok, _ := store.JobByPingToken(v); ok {
		return true
	}
	return false
}

func parserWarnsUnknown(t *testing.T, k, v string) bool {
	t.Helper()
	_, diags, err := crontab.Parse(strings.NewReader("# tick: "+k+"="+v+"\n* * * * * true\n"), "x", crontab.User)
	if err != nil {
		t.Fatal(err)
	}
	for _, d := range diags {
		if strings.Contains(d.Message, "unknown key") {
			return true
		}
	}
	return false
}

func TestAnnotationKeysHaveConsumers(t *testing.T) {
	for k := range crontab.KnownAnnotationKeys {
		v, ok := samples[k]
		if !ok {
			t.Errorf("known key %q has no sample value in this test; add one and make sure something consumes it", k)
			continue
		}
		agent, as, cp := agentConsumes(t, k, v), assertConsumes(k, v), controlPlaneConsumes(t, k, v)
		if !agent && !as && !cp {
			t.Errorf("known key %q is accepted silently but nothing consumes it", k)
		}
		if parserWarnsUnknown(t, k, v) {
			t.Errorf("parser warns about known key %q", k)
		}
	}
	for k := range samples {
		if !crontab.KnownAnnotationKeys[k] {
			t.Errorf("sample key %q is not in KnownAnnotationKeys", k)
		}
	}
}

func TestConsumedKeysAreKnown(t *testing.T) {
	var consumed []string
	consumed = append(consumed, api.AgentAnnotationKeys...)
	consumed = append(consumed, api.ControlPlaneAnnotationKeys...)
	consumed = append(consumed, assert.Keys()...)
	for k := range assert.KeyAliases {
		consumed = append(consumed, k)
	}
	for _, k := range consumed {
		if !crontab.KnownAnnotationKeys[k] {
			t.Errorf("consumed key %q is missing from crontab.KnownAnnotationKeys", k)
		}
	}
	// Each agent key really is read by ParseOptions, each control-plane key by the control plane.
	for _, k := range api.AgentAnnotationKeys {
		if !agentConsumes(t, k, samples[k]) {
			t.Errorf("api.AgentAnnotationKeys has %q but ParseOptions ignores it", k)
		}
	}
	for _, k := range api.ControlPlaneAnnotationKeys {
		if !controlPlaneConsumes(t, k, samples[k]) {
			t.Errorf("api.ControlPlaneAnnotationKeys has %q but the control plane ignores it", k)
		}
	}
	for _, k := range assert.Keys() {
		if !assertConsumes(k, samples[k]) {
			t.Errorf("assert.Keys has %q but Evaluate ignores it", k)
		}
	}
}

// Keys nothing consumes must be warned about by both the parser and ParseOptions, and must
// not change any control-plane decision. (These were once listed as known but did nothing.)
func TestUnconsumedKeysWarn(t *testing.T) {
	keys := []string{"grace", "jitter", "disabled", "tags", "expect.maxsize", "expect.stderr~", "expect.stdout!~", "retry", "Name"}
	sort.Strings(keys)
	for _, k := range keys {
		v := "5m"
		if !parserWarnsUnknown(t, k, v) {
			t.Errorf("parser accepts unconsumed key %q silently", k)
		}
		if _, warns := scheduler.ParseOptions(map[string]string{k: v}); len(warns) == 0 {
			t.Errorf("ParseOptions accepts unconsumed key %q silently", k)
		}
		if controlPlaneConsumes(t, k, v) {
			t.Errorf("control plane reacts to %q, which is not a known key", k)
		}
	}
}
