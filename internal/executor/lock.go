package executor

import (
	"crypto/sha1"
	"encoding/hex"
	"errors"
	"path/filepath"
	"strings"
)

var errLocked = errors.New("lock held")

// LockPath is the lock file for jobID inside dir: a readable, filesystem-safe name plus a short
// hash, so distinct IDs never collide after sanitizing.
func LockPath(dir, jobID string) string {
	safe := strings.Map(func(r rune) rune {
		switch {
		case r >= 'a' && r <= 'z', r >= 'A' && r <= 'Z', r >= '0' && r <= '9', r == '-', r == '_', r == '.':
			return r
		}
		return '_'
	}, jobID)
	if len(safe) > 64 {
		safe = safe[:64]
	}
	sum := sha1.Sum([]byte(jobID))
	return filepath.Join(dir, safe+"-"+hex.EncodeToString(sum[:4])+".lock")
}
