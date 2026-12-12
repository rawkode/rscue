@experiment(openlists)

package parity

#Defaults: [1]
result: {
	extended: [1] & [_, 2]
	typed:    [...int] & [1, 2]
	explicit: #[1, 2]
	opened:   #Defaults... & [_, 2]
	count:    len(typed)
	sliced:   explicit[1:] & [2, 3]
}
