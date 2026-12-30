return {
  luau = {
    languagemode = "nonstrict",
    -- `luau-analyze` reports `#` on untyped strings as `TableOperations`, and `ImplicitReturn` is style.
    lint = { TableOperations = false, ImplicitReturn = false },
    aliases = { nigiri = "./lib/nigiri" },
  },
  lute = {
    check = { definitions = { nigiri = "./nigiri.d.luau" } },
    lint = {
      rulepaths = { "./lint" },
      ruleconfigs = {
        -- Test setup calls fail the test anyway, at the assertion that needed them.
        dropped_nigiri_error = { ignores = { "**/tests/**", "lib/nigiri/test_helpers.lua" } },
      },
    },
  },
}
