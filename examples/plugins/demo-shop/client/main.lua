-- demo-shop client script (runs in sandboxed Luau VM on client)
local isOpen = false

local function setOpen(open)
    isOpen = open
    ui.show(open)
    ui.setFocus(open, open)
    native.call("FREEZE_ENTITY_POSITION", open)
end

input.bindKey("E", function()
    if isOpen then
        setOpen(false)
    else
        setOpen(true)
        revived.emitServer("open", {})
    end
end)

revived.onServer("catalog", function(data)
    ui.send({ type = "catalog", payload = data })
end)

revived.onServer("receipt", function(data)
    ui.send({ type = "receipt", payload = data })
end)

ui.onMessage("buy", function(data)
    revived.emitServer("buy", data)
end)

ui.onMessage("close", function()
    setOpen(false)
end)
