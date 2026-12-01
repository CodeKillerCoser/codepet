package main

func (p *provider) getConversation(params object) (object, error) {
	resource := obj(params["conversation"])
	if e := p.refreshNative(resource, false); e != nil {
		return nil, e
	}
	p.mu.Lock()
	c, e := p.conversationLocked(resource)
	a := p.client
	p.mu.Unlock()
	if e != nil {
		return nil, e
	}
	c.op.Lock()
	defer c.op.Unlock()
	if a != nil {
		if e = p.loadHistory(c, a); e != nil {
			return nil, e
		}
	} else {
		return nil, protocolError("not_ready", "start agy to read native conversation history")
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	return p.historyLocked(params)
}
