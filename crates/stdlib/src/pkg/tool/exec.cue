
Run: {
	$id:         _id
	_id:         "tool/exec.Run"
	cmd:         string | [string, ...string]
	dir?:        string
	env:         *{[string]: string} | [...=~"="]
	stdout:      *null | string | bytes
	stderr:      *null | string | bytes
	stdin:       *null | string | bytes
	success:     bool
	mustSucceed: bool | *true
}
