package controlplane_test

import (
	"testing"

	"tick/controlplane"
	"tick/controlplane/storetest"
)

func TestMemStoreConformance(t *testing.T) {
	storetest.Run(t, func(t *testing.T) controlplane.Store { return controlplane.NewMemStore(nil) })
}
