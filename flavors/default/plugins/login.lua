-- Sign in to model providers that use OAuth, without leaving the session.
--
--   /login                      list the sign-ins and their state
--   /login <name> [account]     sign in (a named account is optional)
--   /login anthropic --manual   paste a code instead of using a local browser
--   /logout <name> [account]    forget the stored tokens
--
-- The sign-ins are the built-in ones (anthropic, openai-chatgpt,
-- github-copilot) plus those a provider declares in init.lua with
-- auth = { oauth = { ... } }. API keys are not handled here: use
-- `rness auth set-key` in a terminal.
--
-- Configure via init.lua:
--   rness.login_ui = {
--     open_browser = true,  -- false: only show the address (e.g. over SSH)
--   }

local config = rness.login_ui or {}
local open_browser = config.open_browser
if open_browser == nil then open_browser = true end
if type(open_browser) ~= "boolean" then
  error("rness.login_ui.open_browser must be true or false, got " .. tostring(open_browser))
end

local function listing()
  local lines = {}
  for _, flow in ipairs(rness.auth.flows()) do
    local accounts = {}
    if flow.signed_in then accounts[1] = "signed in" end
    for _, account in ipairs(flow.accounts) do accounts[#accounts + 1] = "account " .. account end
    local state = #accounts > 0 and table.concat(accounts, ", ") or "→ /login " .. flow.id
    lines[#lines + 1] = flow.id .. "  " .. flow.label .. "  " .. state
  end
  return table.concat(lines, "\n")
end

-- "<name> [account] [--manual]"
local function parse(input, usage)
  local words, manual = {}, false
  for word in (input or ""):gmatch("%S+") do
    if word == "--manual" then manual = true else words[#words + 1] = word end
  end
  if #words > 2 or (manual and #words == 0) then error("Usage: " .. usage, 0) end
  return words[1], words[2], manual
end

local function named(label, account)
  return account and (label .. " (account " .. account .. ")") or label
end

rness.commands.register {
  name = "login",
  description = "List provider sign-ins, or sign in to one",
  usage = "[<name> [account] [--manual]]",
  complete = function()
    local ids = {}
    for _, flow in ipairs(rness.auth.flows()) do ids[#ids + 1] = flow.id end
    return ids
  end,
  run = function(ctx)
    local name, account, manual = parse(ctx.raw_input, "/login [<name> [account] [--manual]]")
    if not name then return { message = listing(), data = { flows = rness.auth.flows() } } end
    local result = rness.auth.login(name, {
      session = ctx.session, account = account, manual = manual, open_browser = open_browser,
    })
    local who = result.who and (": " .. result.who) or ""
    return { message = "Signed in to " .. named(result.label, account) .. who .. "." }
  end,
}

rness.commands.register {
  name = "logout",
  description = "Forget a provider sign-in",
  usage = "<name> [account]",
  complete = function()
    local choices = {}
    for _, flow in ipairs(rness.auth.flows()) do
      if flow.signed_in then choices[#choices + 1] = flow.id end
      for _, account in ipairs(flow.accounts) do choices[#choices + 1] = flow.id .. " " .. account end
    end
    return choices
  end,
  run = function(ctx)
    local usage = "/logout <name> [account]"
    local name, account, manual = parse(ctx.raw_input, usage)
    if not name or manual then error("Usage: " .. usage, 0) end
    local removed = rness.auth.logout(name, { account = account })
    return { message = (removed and "Signed out of " or "No stored sign-in for ")
      .. named(name, account) .. "." }
  end,
}
