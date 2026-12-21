-- Tenant id of the guest org a proposal belongs to; NULL is the home org.
ALTER TABLE agent_proposals ADD COLUMN org TEXT;
ALTER TABLE agent_reaction_proposals ADD COLUMN org TEXT;
