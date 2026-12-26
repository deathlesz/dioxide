# Helpers shared by the NixOS and Home Manager modules.
{ lib }:
let
  inherit (builtins)
    attrNames
    isAttrs
    isList
    length
    mapAttrs
    ;

  isEmpty =
    value:
    value == null || (isList value && value == [ ]) || (isAttrs value && length (attrNames value) == 0);

  # `agents.roles.<name>.tools` is the one list whose empty value is a choice
  # ("this role gets no tools") rather than an unset leaf, so the walk keeps it.
  # An unset list is still null and is dropped like every other unset leaf.
  isExplicitEmptyRoleTools =
    path: value:
    isList value
    && value == [ ]
    && length path == 4
    && builtins.elemAt path 0 == "agents"
    && builtins.elemAt path 1 == "roles"
    && builtins.elemAt path 3 == "tools";

  # Drop unset leaves and the sections they would leave empty, so a module
  # never writes a key it was not given and never overrides a lower config
  # layer with an empty value.
  pruneAt =
    path: value:
    if isAttrs value then
      lib.filterAttrs (
        name: child: isExplicitEmptyRoleTools (path ++ [ name ]) child || !(isEmpty child)
      ) (mapAttrs (name: child: pruneAt (path ++ [ name ]) child) value)
    else
      value;

  prune = pruneAt [ ];

  # Skill names become single path components under the skills root, so they
  # must not be hidden (a leading dot), contain a separator, or resolve to a
  # parent directory.
  isValidSkillName = name: builtins.match "[A-Za-z0-9_-][A-Za-z0-9._-]*" name != null;
in
{
  inherit prune isValidSkillName;

  # Render the settings as one TOML file, or null when nothing is configured.
  # A null result means the caller must not create a config file at all.
  render =
    {
      pkgs,
      settings,
    }:
    let
      withPaths = settings // {
        skills = (settings.skills or { }) // {
          paths = map toString ((settings.skills or { }).paths or [ ]);
        };
      };

      pruned = prune withPaths;
    in
    if pruned == { } then null else (pkgs.formats.toml { }).generate "dx-config.toml" pruned;

  invalidSkillNames = names: builtins.filter (name: !(isValidSkillName name)) names;
}
