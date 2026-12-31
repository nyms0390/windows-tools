# Says what a PowerShell text would run, from the parser's tree alone. The text is in WT_COMMAND
# and is data here: no part of it is run, and no command it names is looked up through PowerShell,
# which would load the module that holds it. Only the language and .NET are used, no cmdlet of a
# module, so that nothing is loaded to answer.
$ErrorActionPreference = 'Stop'
$PSModuleAutoLoadingPreference = 'None'
try {
    $text = [string][Environment]::GetEnvironmentVariable('WT_COMMAND')
    $same = [StringComparer]::OrdinalIgnoreCase
    $language = 'System.Management.Automation.Language.'

    # PowerShell reads files while it parses some statements, before anything is run: the module or
    # assembly a using statement names, and those a workflow or a configuration needs. A text that
    # holds their keywords is not given to the parser. A keyword is a whole run of letters, digits
    # and underscores, compared as PowerShell's own table of keywords compares.
    $held = @{}
    foreach ($word in [regex]::Split($text, '[^\p{L}\p{Nd}_]+')) {
        foreach ($keyword in 'using', 'module', 'assembly', 'workflow', 'configuration') {
            if ($same.Equals($word, $keyword)) { $held[$keyword] = $true }
        }
    }
    $loads = $null
    if ($held['using'] -and ($held['module'] -or $held['assembly'])) { $loads = 'using' }
    elseif ($held['workflow']) { $loads = 'workflow' }
    elseif ($held['configuration']) { $loads = 'configuration' }
    if ($loads) {
        [Console]::Out.Write('{' + (Quote 'refused') + ':' + (Quote $loads) + '}')
        exit 0
    }

    $tokens = $null
    $errors = $null
    $tree = [System.Management.Automation.Language.Parser]::ParseInput($text, [ref]$tokens, [ref]$errors)
    $every = [Func[System.Management.Automation.Language.Ast, bool]] { $true }
    $nodes = $tree.FindAll($every, $true)

    # What a name means in a session that has loaded nothing: its aliases, functions and cmdlets,
    # as the session's own description lists them.
    $aliases = [Collections.Generic.Dictionary[string, string]]::new($same)
    $functions = [Collections.Generic.HashSet[string]]::new($same)
    $cmdlets = [Collections.Generic.Dictionary[string, string]]::new($same)
    $session = [System.Management.Automation.Runspaces.InitialSessionState]::CreateDefault()
    foreach ($entry in $session.Commands) {
        $type = $entry.GetType().Name
        if ($type -eq 'SessionStateAliasEntry') { $aliases[$entry.Name] = $entry.Definition }
        elseif ($type -eq 'SessionStateFunctionEntry') { [void]$functions.Add($entry.Name) }
        elseif ($type -eq 'SessionStateCmdletEntry') {
            $from = ''
            if ($entry.PSSnapIn) { $from = $entry.PSSnapIn.Name } elseif ($entry.Module) { $from = $entry.Module.Name }
            $cmdlets[$entry.Name] = $from
        }
    }
    # And the functions the text itself defines.
    foreach ($node in $nodes) {
        if ($node.GetType().FullName -eq ($language + 'FunctionDefinitionAst')) {
            $name = [string]$node.Name
            foreach ($scope in 'global:', 'script:', 'local:', 'private:') {
                if ($name.StartsWith($scope, [StringComparison]::OrdinalIgnoreCase)) { $name = $name.Substring($scope.Length) }
            }
            [void]$functions.Add($name)
        }
    }
    $folders = @()
    foreach ($folder in ([string]$env:PATH).Split([IO.Path]::PathSeparator)) {
        if ($folder.Trim()) { $folders += $folder.Trim() }
    }
    $endings = @('.ps1')
    foreach ($ending in ([string]$env:PATHEXT).Split(';')) {
        if ($ending.Trim()) { $endings += $ending.Trim() }
    }
    $endings += ''
    # The names of the files in each folder of PATH, read once, when the first name is looked for.
    $path = @{ names = $null }
    function OnPath([string]$name) {
        if ($null -eq $path.names) {
            $path.names = @()
            foreach ($folder in $folders) {
                $names = [Collections.Generic.HashSet[string]]::new($same)
                try {
                    foreach ($file in [IO.Directory]::GetFiles($folder)) { [void]$names.Add([IO.Path]::GetFileName($file)) }
                } catch { }
                $path.names += , $names
            }
        }
        # The first file of that name, folder by folder, as PowerShell looks.
        foreach ($names in $path.names) {
            foreach ($ending in $endings) {
                if ($names.Contains($name + $ending)) {
                    if (($name + $ending).EndsWith('.ps1', [StringComparison]::OrdinalIgnoreCase)) { return 'script' }
                    return 'application'
                }
            }
        }
        return $null
    }

    # The name after aliases, and what kind of command it is.
    function Resolved([string]$name) {
        $to = $null
        for ($step = 0; $step -lt 8 -and $aliases.TryGetValue($name, [ref]$to); $step++) { $name = $to }
        if ($functions.Contains($name)) { return $name, 'function' }
        $from = $null
        $known = $cmdlets.TryGetValue($name, [ref]$from)
        # The cmdlets of this module are in every session from its start.
        if ($known -and $same.Equals($from, 'Microsoft.PowerShell.Core')) { return $name, 'cmdlet' }
        if ($name.IndexOfAny([char[]](92, 47, 58)) -ge 0) {
            # A cmdlet named with its module, or a file by its path. The file is not looked for.
            $cut = $name.LastIndexOf([char]92)
            if ($cut -gt 0) {
                $last = $name.Substring($cut + 1)
                if ($cmdlets.TryGetValue($last, [ref]$from) -and $same.Equals($from, $name.Substring(0, $cut))) {
                    return $last, 'cmdlet'
                }
            }
            if ($name.EndsWith('.ps1', [StringComparison]::OrdinalIgnoreCase)) { return $name, 'script' }
            return $name, 'application'
        }
        # A bare name. PowerShell looks in the folders of PATH before it loads the module of a
        # cmdlet that is not loaded yet, so a file of that name there is what would run.
        if ($name.IndexOfAny([char[]](42, 63, 91, 93)) -lt 0) {
            $file = OnPath $name
            if ($file) { return $name, $file }
        }
        if ($known) { return $name, 'cmdlet' }
        return $name, 'unknown'
    }

    # The text of an argument that is a constant; null for a variable or an expression.
    function Constant($node) {
        if ($null -eq $node) { return $null }
        $type = $node.GetType().FullName
        if ($type -eq ($language + 'StringConstantExpressionAst')) { return [string]$node.Value }
        if ($type -eq ($language + 'ConstantExpressionAst')) { return [string]$node.Extent.Text }
        return $null
    }
    function Flag($holds) {
        if ($holds) { 'true' } else { 'false' }
    }

    # Types that only hold a value: making one from a text, as a cast does, touches nothing.
    $plain = [Collections.Generic.HashSet[string]]::new($same)
    foreach ($name in 'string', 'char', 'bool', 'boolean', 'byte', 'sbyte', 'int16', 'uint16', 'int32', 'uint32',
        'int64', 'uint64', 'single', 'double', 'decimal', 'datetime', 'datetimeoffset', 'timespan', 'guid', 'version',
        'uri', 'array', 'object', 'void', 'math', 'environment') {
        [void]$plain.Add($name)
        [void]$plain.Add('System.' + $name)
    }
    foreach ($name in 'int', 'long', 'short', 'ushort', 'uint', 'ulong', 'float', 'switch', 'hashtable', 'ordered',
        'pscustomobject', 'psobject', 'regex', 'xml', 'ref', 'ipaddress', 'System.Collections.Hashtable',
        'System.Management.Automation.SwitchParameter', 'System.Management.Automation.PSObject',
        'System.Management.Automation.PSCustomObject', 'System.Text.RegularExpressions.Regex', 'System.Xml.XmlDocument',
        'System.Net.IPAddress') {
        [void]$plain.Add($name)
    }
    $marks = [Collections.Generic.HashSet[string]]::new($same)
    foreach ($name in 'Parameter', 'CmdletBinding', 'Alias', 'OutputType', 'AllowNull', 'AllowEmptyString',
        'AllowEmptyCollection', 'ValidateNotNull', 'ValidateNotNullOrEmpty', 'ValidateSet', 'ValidateRange',
        'ValidatePattern', 'ValidateLength', 'ValidateCount', 'ValidateScript', 'SupportsWildcards') {
        [void]$marks.Add($name)
        [void]$marks.Add($name + 'Attribute')
        [void]$marks.Add('System.Management.Automation.' + $name)
        [void]$marks.Add('System.Management.Automation.' + $name + 'Attribute')
    }
    function Plain($type) {
        while ($type.GetType().Name -eq 'ArrayTypeName') { $type = $type.ElementType }
        $type.GetType().Name -eq 'TypeName' -and $plain.Contains([string]$type.FullName)
    }

    $found = @{}
    # What is assigned to: a variable of a PowerShell drive, as $env: is, or a member or an item of an
    # object.
    function Assigned($target) {
        foreach ($inner in $target.FindAll($every, $true)) {
            $type = $inner.GetType().Name
            if ($type -eq 'VariableExpressionAst' -and $inner.VariablePath.IsDriveQualified) { $found['assignment_to_drive'] = $true }
            if ($type -eq 'MemberExpressionAst' -or $type -eq 'IndexExpressionAst') { $found['member_call'] = $true }
        }
    }
    # The commands and redirections, each with where it starts in the text.
    $commands = [Collections.Generic.List[string]]::new()
    $commandsAt = [Collections.Generic.List[int]]::new()
    $redirects = [Collections.Generic.List[string]]::new()
    $redirectsAt = [Collections.Generic.List[int]]::new()
    $plainNames = [Collections.Generic.HashSet[string]]::new($same)
    foreach ($name in '_', 'true', 'false', 'null') { [void]$plainNames.Add($name) }
    foreach ($node in $nodes) {
        $type = $node.GetType().Name
        if ($type -eq 'CommandAst') {
            $name = $node.GetCommandName()
            $resolved = $null
            $kind = 'unknown'
            if ($null -eq $name) {
                $found['command_expression'] = $true
                $name = [string]$node.CommandElements[0].Extent.Text
                if ($name.Length -gt 200) {
                    # Not through the middle of a character that is two units.
                    $kept = 200
                    if ([char]::IsHighSurrogate($name[199])) { $kept = 199 }
                    $name = $name.Substring(0, $kept)
                }
            } else {
                $resolved, $kind = Resolved $name
                $bare = $resolved.Substring($resolved.LastIndexOf([char]92) + 1)
                if ($same.Equals($bare, 'Invoke-Expression')) { $found['invoke_expression'] = $true }
                if ($same.Equals($bare, 'Add-Type')) { $found['type_definition'] = $true }
                if ($same.Equals($bare, 'ForEach-Object') -or $same.Equals($bare, 'Where-Object')) {
                    # Given a name in place of a script block to run, they call or read the member of
                    # that name on each thing: ForEach-Object Delete deletes. A script block is such a
                    # name too where a name is taken, as after -MemberName. So only a script block that
                    # stands by itself, or after a parameter that can be none but one of those that
                    # take a script block to run, is no member.
                    foreach ($given in $node.CommandElements) {
                        if ($given -eq $node.CommandElements[0]) { continue }
                        $runs = $true
                        if ($given.GetType().Name -eq 'CommandParameterAst') {
                            $written = [string]$given.ParameterName
                            $runs = $false
                            foreach ($taking in 'Begin', 'Process', 'End', 'RemainingScripts', 'FilterScript') {
                                if ($written -and $taking.StartsWith($written, [StringComparison]::OrdinalIgnoreCase)) { $runs = $true }
                            }
                            foreach ($naming in 'MemberName', 'ArgumentList', 'Property', 'Value', 'InputObject') {
                                if ($naming.StartsWith($written, [StringComparison]::OrdinalIgnoreCase)) { $runs = $false }
                            }
                            $given = $given.Argument
                        }
                        if (-not $runs -or ($null -ne $given -and $given.GetType().Name -ne 'ScriptBlockExpressionAst')) { $found['member_call'] = $true }
                    }
                }
            }
            $arguments = [Collections.Generic.List[string]]::new()
            for ($place = 1; $place -lt $node.CommandElements.Count; $place++) {
                $element = $node.CommandElements[$place]
                $parameter = $null
                $value = $null
                $constant = $true
                if ($element.GetType().Name -eq 'CommandParameterAst') {
                    $parameter = [string]$element.ParameterName
                    if ($null -ne $element.Argument) {
                        $value = Constant $element.Argument
                        $constant = $null -ne $value
                    }
                } else {
                    $value = Constant $element
                    $constant = $null -ne $value
                }
                $arguments.Add('{' + (Quote 'parameter') + ':' + (Told $parameter) + ',' + (Quote 'text') + ':' + (Told $value) + ',' + (Quote 'constant') + ':' + (Flag $constant) + '}')
            }
            $commandsAt.Add($node.Extent.StartOffset)
            $commands.Add('{' + (Quote 'name') + ':' + (Quote $name) + ',' + (Quote 'resolved') + ':' + (Told $resolved) + ',' + (Quote 'kind') + ':' + (Quote $kind) + ',' + (Quote 'arguments') + ':' + (Listed $arguments) + '}')
        }
        elseif ($type -eq 'FileRedirectionAst') {
            $to = Constant $node.Location
            $redirectsAt.Add($node.Extent.StartOffset)
            $redirects.Add('{' + (Quote 'to') + ':' + (Told $to) + ',' + (Quote 'append') + ':' + (Flag $node.Append) + ',' + (Quote 'constant') + ':' + (Flag ($null -ne $to)) + '}')
        }
        elseif ($type -eq 'InvokeMemberExpressionAst') {
            $found['member_call'] = $true
            $on = $node.Expression
            if ($node.Static -and $on.GetType().Name -eq 'TypeExpressionAst' -and $same.Equals((Constant $node.Member), 'Create')) {
                $made = [string]$on.TypeName.FullName
                if ($same.Equals($made, 'scriptblock') -or $made.EndsWith('.ScriptBlock', [StringComparison]::OrdinalIgnoreCase)) {
                    $found['invoke_expression'] = $true
                }
            }
        }
        elseif ($type -eq 'AssignmentStatementAst') {
            $found['assignment'] = $true
            Assigned $node.Left
        }
        elseif ($type -eq 'UnaryExpressionAst') {
            if ([string]$node.TokenKind -like '*PlusPlus' -or [string]$node.TokenKind -like '*MinusMinus') {
                $found['assignment'] = $true
                Assigned $node.Child
            }
        }
        # Each of these puts a value in its variable as an assignment does: a loop's, a parameter's,
        # and one given by reference.
        elseif ($type -eq 'ForEachStatementAst') { Assigned $node.Variable }
        elseif ($type -eq 'ParameterAst') { Assigned $node.Name }
        elseif ($type -eq 'ConvertExpressionAst') {
            if ($same.Equals([string]$node.Type.TypeName.FullName, 'ref')) { Assigned $node.Child }
        }
        elseif ($type -eq 'VariableExpressionAst') {
            if ($node.Splatted) { $found['splat'] = $true }
            if ($node.Splatted -or -not $plainNames.Contains([string]$node.VariablePath.UserPath)) { $found['variable'] = $true }
        }
        elseif ($type -eq 'PipelineAst') {
            if ($node.PipelineElements.Count -gt 0 -and $node.PipelineElements[0].GetType().Name -ne 'CommandAst') { $found['expression_input'] = $true }
        }
        elseif ($type -eq 'SwitchStatementAst') {
            # It reads the file it names, which no command shows.
            if (([string]$node.Flags).Contains('File')) { $found['other'] = $true }
        }
        elseif ($type -eq 'TypeDefinitionAst') { $found['type_definition'] = $true }
        elseif ($type -eq 'TypeExpressionAst' -or $type -eq 'TypeConstraintAst') {
            if (-not (Plain $node.TypeName)) { $found['other'] = $true }
        }
        elseif ($type -eq 'AttributeAst') {
            if (-not $marks.Contains([string]$node.TypeName.FullName)) { $found['other'] = $true }
        }
        elseif ($type -eq 'UsingStatementAst' -or $type -eq 'ConfigurationDefinitionAst' -or $type -eq 'DynamicKeywordStatementAst') {
            $found['other'] = $true
        }
    }
    # In the order they are written, which is not the order the tree is walked in: a trap comes
    # first in its block there.
    function Ordered($items, $places) {
        $items = [string[]]$items.ToArray()
        [Array]::Sort([int[]]$places.ToArray(), $items)
        , $items
    }
    $commands = Ordered $commands $commandsAt
    $redirects = Ordered $redirects $redirectsAt
    $dynamic = [Collections.Generic.List[string]]::new()
    # Every kind that is looked for, which the answer names too: one that is not among them was not.
    $reports = [Collections.Generic.List[string]]::new()
    foreach ($reason in 'member_call', 'command_expression', 'invoke_expression', 'assignment_to_drive', 'type_definition', 'assignment', 'splat', 'expression_input', 'variable', 'other') {
        $reports.Add((Quote $reason))
        if ($found[$reason]) { $dynamic.Add((Quote $reason)) }
    }
    $said = [Collections.Generic.List[string]]::new()
    foreach ($problem in $errors) {
        if ($said.Count -lt 20) { $said.Add((Quote ([string]$problem.Message))) }
    }
    [Console]::Out.Write('{' + (Quote 'commands') + ':' + (Listed $commands) + ',' + (Quote 'redirects') + ':' + (Listed $redirects) + ',' + (Quote 'dynamic') + ':' + (Listed $dynamic) + ',' + (Quote 'reports') + ':' + (Listed $reports) + ',' + (Quote 'errors') + ':' + (Listed $said) + '}')
} catch {
    [Console]::Out.Write('{' + (Quote 'failed') + ':' + (Quote ([string]$_)) + '}')
}
