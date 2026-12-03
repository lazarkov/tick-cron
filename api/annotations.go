package api

// Annotation keys a "# tick:" crontab comment may carry (JobSpec.Annotations). The expect.*
// assertion keys live in internal/assert. Every key here must have a consumer; a test in
// internal/crontab fails when this list, the parser's KnownAnnotationKeys and the consumers drift.
const (
	// Read by the agent (scheduler.ParseOptions).
	AnnotationName    = "name"    // job name: the key for logs, locks and alerts
	AnnotationRetries = "retries" // retry a failed run this many times
	AnnotationBackoff = "backoff" // wait before the first retry; doubles each time
	AnnotationTimeout = "timeout" // agent: kill the run; control plane: too_long threshold
	AnnotationLock    = "lock"    // overlap lock (default true)
	AnnotationCatchUp = "catchup" // run once after missed fire times

	// Read by the control plane.
	AnnotationAlert = "alert" // alert routes, e.g. "slack:#ops,webhook" or "none"
	AnnotationLate  = "late"  // missed-run grace period
	AnnotationPing  = "ping"  // heartbeat token for POST /v1/ping/{token}
)

// AgentAnnotationKeys are the keys the agent acts on.
var AgentAnnotationKeys = []string{
	AnnotationName, AnnotationRetries, AnnotationBackoff, AnnotationTimeout, AnnotationLock, AnnotationCatchUp,
}

// ControlPlaneAnnotationKeys are the keys the control plane acts on.
var ControlPlaneAnnotationKeys = []string{AnnotationAlert, AnnotationLate, AnnotationPing, AnnotationTimeout}
