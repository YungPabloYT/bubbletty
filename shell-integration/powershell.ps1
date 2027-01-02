if (-not (Get-Variable -Name BubblettyOriginalPrompt -Scope Global -ErrorAction SilentlyContinue)) {
    $originalPrompt = Get-Command prompt -CommandType Function -ErrorAction SilentlyContinue
    if ($originalPrompt) {
        $global:BubblettyOriginalPrompt = $originalPrompt.ScriptBlock
    }
}

function global:prompt {
    $lastExitCode = if ($?) { 0 } else { 1 }
    $location = Get-Location
    $promptText = if ($global:BubblettyOriginalPrompt) {
        (& $global:BubblettyOriginalPrompt) -join ''
    } else {
        'PS> '
    }
    $workingDirectory = ''
    if ($location.Provider.Name -eq 'FileSystem') {
        $path = $location.Path.Replace('\', '/')
        $path = [Uri]::EscapeDataString($path).Replace('%2F', '/')
        if (-not $path.StartsWith('/')) {
            $path = "/$path"
        }
        $workingDirectory = "`e]7;file://$path`a"
    }
    "$workingDirectory`e]133;D;$lastExitCode`a`e]133;A`a$promptText`e]133;B`a"
}

if (Get-Module -Name PSReadLine) {
    Set-PSReadLineKeyHandler -Key Enter -ScriptBlock {
        $line = ''
        $cursor = 0
        [Microsoft.PowerShell.PSConsoleReadLine]::GetBufferState([ref]$line, [ref]$cursor)
        if (-not [string]::IsNullOrWhiteSpace($line)) {
            [Console]::Write("`e]133;C`a")
        }
        [Microsoft.PowerShell.PSConsoleReadLine]::AcceptLine()
    }
}
