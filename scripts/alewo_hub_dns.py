"""Reach a newly created public name without asking the local resolver too early.

A resolver that is asked before the name is published may remember "does not
exist" for a minute or longer. DNS over HTTPS answers without that cache.
"""
import http.client
import ipaddress
import json
import socket
import urllib.parse
import urllib.request

# Contacted by address, so looking them up needs no resolver. They see only the public host name.
RESOLVERS = ("https://1.1.1.1/dns-query", "https://8.8.8.8/resolve")
_known = {}


class NotPublished(OSError):
    """The name does not exist yet."""


def lookup(host):
    """Return addresses, or None when no resolver can be reached. Raise NotPublished if the name is missing."""
    if host in _known:
        return _known[host]
    direct = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    for resolver in RESOLVERS:
        query = urllib.parse.urlencode({"name": host, "type": "A"})
        try:
            request = urllib.request.Request(f"{resolver}?{query}", headers={"Accept": "application/dns-json"})
            with direct.open(request, timeout=3) as reply:
                document = json.loads(reply.read(65536))
            answers = [str(ipaddress.ip_address(row["data"])) for row in document.get("Answer", ())
                       if row.get("type") == 1]
        except (OSError, ValueError, KeyError, TypeError, AttributeError):
            continue
        if not answers:
            raise NotPublished(f"{host} is not published yet")
        _known[host] = answers
        return answers
    return None


def connect(address, *args, **kwargs):
    host, port = address
    error = None
    for target in lookup(host) or (host,):
        try:
            return socket.create_connection((target, port), *args, **kwargs)
        except OSError as failure:
            error = failure
    # A relay may move the name, so ask again next time.
    _known.pop(host, None)
    raise error


class PublicConnection(http.client.HTTPSConnection):
    """The certificate is still verified for the host name, whichever address is used."""

    def connect(self):
        if not self._tunnel_host:  # An HTTP proxy resolves the name itself.
            self._create_connection = connect
        super().connect()
