# JSON by hand, in ASCII: nothing a cmdlet or a console encoding could change.
function Quote([string]$text) {
    $quoted = [Text.StringBuilder]::new()
    [void]$quoted.Append([char]34)
    for ($at = 0; $at -lt $text.Length; $at++) {
        $letter = $text[$at]
        $code = [int]$letter
        if ($code -eq 34 -or $code -eq 92) { [void]$quoted.Append([char]92).Append($letter) }
        elseif ($code -ge 0xD800 -and $code -le 0xDFFF) {
            # One character in two halves. A half without the other is none, and no JSON: the mark
            # for a character that cannot be told stands for it.
            $next = 0
            if ($at + 1 -lt $text.Length) { $next = [int]$text[$at + 1] }
            if ($code -le 0xDBFF -and $next -ge 0xDC00 -and $next -le 0xDFFF) {
                [void]$quoted.Append('\u').Append($code.ToString('x4')).Append('\u').Append($next.ToString('x4'))
                $at++
            } else { [void]$quoted.Append('\ufffd') }
        }
        elseif ($code -lt 32 -or $code -gt 126) { [void]$quoted.Append('\u').Append($code.ToString('x4')) }
        else { [void]$quoted.Append($letter) }
    }
    [void]$quoted.Append([char]34)
    $quoted.ToString()
}
function Told($text) {
    if ($null -eq $text) { 'null' } else { Quote ([string]$text) }
}
function Listed($parts) {
    '[' + [string]::Join(',', [string[]]@($parts)) + ']'
}
