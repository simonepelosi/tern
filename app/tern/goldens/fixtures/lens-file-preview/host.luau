local tern = require("tern")
local ui = tern.ui

tern.lens.define("file", {
	open = function()
		return {}
	end,
	line = function(state, line)
		state.path = line.text
	end,
	finish = function() end,
	view = function(state)
		return if state.path then ui.text({ ui.link("deploy", state.path) }) else nil
	end,
})
