-- Фасад над объектами телефона. Выбранный телефон действует до следующего use().
local on_failure = ...
local selected
local default_timeout = 10
local value_type = type
lua_type = value_type

local function current()
  local p = selected or phones()[1]
  if not p then error("прогону не выделен телефон") end
  return p
end

local function ready(p, timeout)
  if not p:wait_ready(timeout) then
    error("телефон " .. p.id .. " не готов")
  end
  return p
end

local function duration(seconds)
  if seconds == nil then return default_timeout end
  if value_type(seconds) ~= "number" or seconds ~= seconds or seconds < 0 or seconds > 600 then
    error("таймаут должен быть числом от 0 до 600 секунд")
  end
  return seconds
end

local function verb(name, action)
  return function(...)
    local ok, result = pcall(action, ...)
    if not ok then
      local p = selected or phones()[1]
      on_failure(p and p.id)
      error(name .. ": " .. tostring(result), 2)
    end
    return result
  end
end

local function locate(p, target, seconds)
  local element = p:wait_for(target, seconds)
  if element == nil then
    error("элемент " .. tostring(target) .. " не найден за " .. seconds .. " с")
  end
  return element
end

use = verb("use", function(id)
  local p = phone(id)
  ready(p, default_timeout)
  selected = p
  return p
end)

local function wait_for(target, seconds)
  local timeout = duration(seconds)
  local deadline = now() + timeout
  local p = ready(current(), timeout)
  return locate(p, target, math.max(0, deadline - now()))
end
wait = verb("wait", wait_for)
find = verb("find", wait_for)

exists = verb("exists", function(target)
  local deadline = now() + default_timeout
  local p = ready(current(), default_timeout)
  return p:wait_for(target, math.max(0, deadline - now())) ~= nil
end)

click = verb("click", function(target, seconds)
  local timeout = duration(seconds)
  local deadline = now() + timeout
  local p = ready(current(), timeout)
  local element = locate(p, target, math.max(0, deadline - now()))
  p:tap(element.x, element.y)
  return element
end)

scrollTo = verb("scrollTo", function(target)
  local deadline = now() + default_timeout
  local p = ready(current(), default_timeout)
  while true do
    local el = p:find_one(target)
    if el then return el end
    local remaining = deadline - now()
    if remaining <= 0 then error("элемент " .. tostring(target) .. " не найден при прокрутке") end
    p:swipe(0.5, 0.8, 0.5, 0.25, {duration = math.min(0.3, remaining)})
    sleep(math.max(0, math.min(0.25, deadline - now())))
  end
end)

screenshot = verb("screenshot", function(name)
  local deadline = now() + default_timeout
  local p = ready(current(), default_timeout)
  local frame = p:frame({timeout = math.max(0, deadline - now())})
  if not frame then error("телефон " .. p.id .. " не прислал кадр") end
  return frame:save(name)
end)

type = verb("type", function(text) return ready(current(), default_timeout):type_text(text) end)
open = verb("open", function(package) return ready(current(), default_timeout):launch(package) end)
press = verb("press", function(name) return ready(current(), default_timeout):button(name) end)
back = function() return press("back") end
home = function() return press("home") end
