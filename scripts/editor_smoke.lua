-- Run in a disposable Neovim profile with CodeCompanion and plenary on runtimepath.
local cc = require("codecompanion")
local binary = assert(vim.env.YOLOP_BIN)
cc.setup({
  adapters = {
    acp = {
      yolop = function()
        return require("codecompanion.adapters").extend("codex", {
          name = "yolop",
          formatted_name = "Yolop",
          commands = { default = { binary, "--acp", "--simulate", "conversation", "--simulation-delay-ms", "0" } },
        })
      end,
    },
  },
})
local chat = assert(cc.chat({ params = { adapter = "yolop" }, user_prompt = "When does the session expire?" }))
local function screen()
  return table.concat(vim.api.nvim_buf_get_lines(chat.bufnr, 0, -1, false), "\n")
end
local function see(text)
  assert(vim.wait(25000, function()
    return screen():find(text, 1, true) ~= nil and not chat.current_request
  end, 50), screen())
end
see("The sample session expires")
vim.api.nvim_buf_set_lines(chat.bufnr, -2, -1, false, { "At the boundary?" })
chat:submit()
see("At exactly one hour")
print(screen())
chat:close()
