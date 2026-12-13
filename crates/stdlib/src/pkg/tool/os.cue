
Value: bool | number | *string | null
Name:  !="" & !~"^[$]"
Setenv: {
	$id: _id
	_id: "tool/os.Setenv"
	{[Name]: Value}
}
Getenv: {
	$id: _id
	_id: "tool/os.Getenv"
	{[Name]: Value}
}
Environ: {
	$id: _id
	_id: "tool/os.Environ"
	{[Name]: Value}
}
Clearenv: {
	$id: _id
	_id: "tool/os.Clearenv"
}
