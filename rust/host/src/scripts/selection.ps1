# Says what is selected in one File Explorer window, or on the desktop, as the shell tells it. The
# window is the number in WT_WINDOW. Only the language and .NET are used, no cmdlet of a module.
$ErrorActionPreference = 'Stop'
$PSModuleAutoLoadingPreference = 'None'
try {
    $shell = [Activator]::CreateInstance([Type]::GetTypeFromProgID('Shell.Application'))
    $views = @()
    if ([Environment]::GetEnvironmentVariable('WT_DESKTOP') -eq '1') {
        # The desktop's own view: CSIDL_DESKTOP 0, SWC_DESKTOP 8, SWFO_NEEDDISPATCH 1.
        $handle = 0
        $desktop = $shell.Windows().FindWindowSW(0, 0, 8, [ref]$handle, 1)
        if ($desktop) { $views += $desktop }
    } else {
        # Each tab of a window is listed with the window's number, and none says which one shows.
        $window = [long][Environment]::GetEnvironmentVariable('WT_WINDOW')
        foreach ($view in $shell.Windows()) {
            if ($view -and [long]$view.HWND -eq $window) { $views += $view }
        }
    }
    $items = [Collections.Generic.List[string]]::new()
    $more = 'false'
    if ($views.Count -eq 1) {
        foreach ($item in $views[0].Document.SelectedItems()) {
            if ($items.Count -ge 2000) {
                $more = 'true'
                break
            }
            # A path only of what is a file or a folder on a disk.
            $path = $null
            if ($item.IsFileSystem) { $path = [string]$item.Path }
            $items.Add('{' + (Quote 'name') + ':' + (Quote ([string]$item.Name)) + ',' + (Quote 'path') + ':' + (Told $path) + '}')
        }
    }
    [Console]::Out.Write('{' + (Quote 'views') + ':' + $views.Count + ',' + (Quote 'items') + ':' + (Listed $items) + ',' + (Quote 'more') + ':' + $more + '}')
} catch {
    [Console]::Out.Write('{' + (Quote 'failed') + ':' + (Quote ([string]$_)) + '}')
}
