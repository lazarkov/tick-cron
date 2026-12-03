package storetest_test

import (
	"testing"

	"tick/controlplane"
	"tick/controlplane/storetest"
)

// The suite checks itself against the reference in-memory store, so a broken assertion in
// the suite shows up here rather than as a mysterious failure of a new Store implementation.
func TestSuiteOnMemStore(t *testing.T) {
	storetest.Run(t, func(t *testing.T) controlplane.Store { return controlplane.NewMemStore(nil) })
}
