# Only complete, single-task EBUSY call paths in the guest's first insmod.
# The trace's parenthesized symbol/address fields are never exported.
BEGIN { result = "UNKNOWN" }
/^# entries-in-buffer\/entries-written:/ {
    if (++headers != 1 || split($3, sizes, "/") != 2 || sizes[1] !~ /^[0-9]+$/ ||
        sizes[2] !~ /^[0-9]+$/ || sizes[1] != sizes[2]) bad = 1
    next
}
/^#/ || /^[[:space:]]*$/ { next }
{
    count++
    if ($1 !~ /-[0-9]+$/ || $2 !~ /^\[[0-9]+\]$/ || $4 !~ /^[0-9]+\.[0-9]+:$/ ||
        $5 !~ /^cvg_[a-z]+:$/ || $6 !~ /^\(/) { bad = 1; next }
    if (loader !~ /^[1-9][0-9]*$/ || $1 !~ ("-" loader "$")) bad = 1
    if (!task) task = $1
    if (task != $1) bad = 1
    name = substr($5, 5, length($5)-5)
    if (name == "bars") {
        if ($(NF-1) !~ /[)]$/ || $NF != "mask=1") bad = 1
    } else if (name ~ /^(enret|bret|mret|rret|pret)$/) {
        if ($(NF-1) !~ /[)]$/) bad = 1
        if ($NF == "rc=-16") name = name "busy"
        else if ($NF != "rc=0") bad = 1
    } else if (name !~ /^(probe|enable|modern|register)$/ || $NF !~ /[)]$/) bad = 1
    path = path " " name
}
END {
    if (!bad && headers == 1 && count == sizes[1]) {
        if (path == " probe enable enretbusy pretbusy")
            result = "ENABLE"
        if (path == " probe enable enret modern bars bretbusy mretbusy pretbusy")
            result = "BAR0"
        if (path == " probe enable enret modern bars bret mretbusy pretbusy")
            result = "AFTER_BAR"
        if (path == " probe enable enret modern bars bret mret register rretbusy pretbusy")
            result = "REGISTER"
    }
    print result
}
