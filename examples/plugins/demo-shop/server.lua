-- demo-shop server plugin (MyVived)
local wallets = {}

revived.state:set("currency", config.currency or "$")

local function findItem(id)
    for _, item in ipairs(config.items or {}) do
        if item.id == id then
            return item
        end
    end
    return nil
end

revived.on("playerJoin", function(player)
    local start = config.startingCash or 500
    wallets[player.id] = start
    player.state:set("cash", start)
    player:notify("Press E to open the Demo Shop (" .. (config.currency or "$") .. tostring(start) .. ")")
end)

revived.on("playerLeave", function(player)
    wallets[player.id] = nil
end)

revived.command("cash", function(player)
    local bal = wallets[player.id] or 0
    player:chat("Balance: " .. (config.currency or "$") .. tostring(bal))
end)

revived.onClient("open", function(player)
    player:emit("catalog", {
        currency = config.currency or "$",
        balance = wallets[player.id] or 0,
        items = config.items or {},
    })
end)

revived.onClient("buy", function(player, data)
    local item = data and findItem(data.id)
    if not item then
        player:emit("receipt", { ok = false, message = "Unknown item." })
        return
    end
    local bal = wallets[player.id] or 0
    if bal < item.price then
        player:emit("receipt", { ok = false, message = "Not enough cash.", balance = bal })
        return
    end
    bal = bal - item.price
    wallets[player.id] = bal
    player.state:set("cash", bal)

    if item.id == "medkit" then
        player:heal()
    elseif item.id == "armor" then
        player:giveArmor(100)
    elseif item.id == "clear_stars" then
        player:setWanted(0)
    end

    player:notify("Purchased " .. item.name .. "!")
    player:emit("receipt", {
        ok = true,
        item = item.id,
        balance = bal,
        message = "Purchased " .. item.name .. "!",
    })
end)
