Register-ArgumentCompleter -Native -CommandName lixun-cli -ScriptBlock {
    param($wordToComplete, $commandAst, $position)
    $tokens = @(
        foreach ($element in $commandAst.CommandElements) {
            if ($element.Extent.StartOffset -ge $position) { break }
            if ($element -is [System.Management.Automation.Language.StringConstantExpressionAst]) {
                $element.Value
            } else {
                $element.Extent.Text
            }
        }
    )
    if ($wordToComplete -eq '') { $tokens += '' }
    $previous = $env:LIXUN_CLI_COMPLETE
    try {
        $env:LIXUN_CLI_COMPLETE = 'powershell'
        lixun-cli -- @tokens | ForEach-Object {
            $value, $help = $_ -split "`t", 2
            if (!$help) { $help = $value }
            $insert = $value
            if ($value -match '[^\w./:-]') { $insert = "'" + $value.Replace("'", "''") + "'" }
            [System.Management.Automation.CompletionResult]::new($insert, $value, 'ParameterValue', $help)
        }
    } finally {
        $env:LIXUN_CLI_COMPLETE = $previous
    }
}
