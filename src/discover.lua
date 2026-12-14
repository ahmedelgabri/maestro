-- Session scope permits metadata queries without joining the user's sessions.
local all = assert(rex.call("session.attach_all", {event_scope = "session"}))
local result = {blocks = {}, skipped = 0}

local function inspect(session, block)
    local function read(method)
        return rex.call("block.method", {
            session_id = session.session_id,
            block_id = block.block_id,
            method = method,
        })
    end

    local process = read("process")
    if not process then
        result.skipped = result.skipped + 1
        return
    end
    local fg = process.foreground
    if not fg then return end

    -- A shell may retain the last agent's status. Nix wrappers can also change the process name.
    local invoked = (fg.invoked_path or ""):match("([^/]+)$")
    local function current(owner)
        return owner and owner.pid == fg.pid and (owner.name == fg.name or owner.name == invoked)
    end

    local row = {session = session.label, host_id = block.host_id, name = fg.name, pid = fg.pid, cwd = fg.cwd}
    local status = read("program_status")
    for _, record in ipairs(status and status.records or {}) do
        if not record.id and current(record.owner) then
            row.app = record.effective_app or record.app
            row.state = record.state
        end
    end

    local resume = read("program_resume_records")
    for _, record in ipairs(resume and resume.records or {}) do
        if record.trusted and record.chosen and current(record.owner) then
            row.program = record.program
            -- Resume commands may contain credentials. Never return the arguments or environment.
            local program = record.program
            for i, arg in ipairs(record.command or {}) do
                if arg == "--" then break end
                local identifies = (program == "pi" and arg == "--session")
                    or (program == "claude" and (arg == "--resume" or arg == "-r" or arg == "--session-id"))
                    or (program == "codex" and i == 2 and arg == "resume")
                    or (program == "agy" and (arg == "--conversation" or arg == "--resume" or arg == "-r"))
                if identifies then
                    local id = record.command[i + 1]
                    if id and #id == 36 and id:match("^[%x%-]+$") then
                        row.conversation_id = id
                    end
                    break
                end
            end
        end
    end
    result.blocks[block.block_id] = row
end

for _, session in ipairs(all.sessions) do
    local list = rex.call("session.list_blocks", {session_id = session.session_id})
    if list then
        for _, block in ipairs(list.blocks) do
            if block.creator_name == "com.superlogical.terminal" then
                inspect(session, block)
            end
        end
    else
        result.skipped = result.skipped + 1
    end
end
return result
