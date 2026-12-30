#import <Foundation/Foundation.h>
#import <Network/Network.h>
#include <arpa/inet.h>
#include <fcntl.h>
#include <ifaddrs.h>
#include <net/if.h>
#include <sys/ioctl.h>
#include <sys/sockio.h>
#include <time.h>
#include <unistd.h>

static const char serviceType[] = "_parcel-bulk._tcp";
static const size_t chunk = 128 << 10;

static unsigned interfaceIndex(const char *ip) {
    struct in_addr v4;
    struct in6_addr v6;
    int family = ip && inet_pton(AF_INET, ip, &v4) ? AF_INET :
                 ip && inet_pton(AF_INET6, ip, &v6) ? AF_INET6 : 0;
    struct ifaddrs *list;
    if (!family || getifaddrs(&list) != 0) return 0;
    unsigned index = 0;
    for (struct ifaddrs *i = list; i; i = i->ifa_next) {
        if (!i->ifa_addr || i->ifa_addr->sa_family != family) continue;
        bool match = family == AF_INET
            ? ((struct sockaddr_in *)i->ifa_addr)->sin_addr.s_addr == v4.s_addr
            : IN6_ARE_ADDR_EQUAL(&((struct sockaddr_in6 *)i->ifa_addr)->sin6_addr, &v6);
        if (match) {
            index = if_nametoindex(i->ifa_name);
            break;
        }
    }
    freeifaddrs(list);
    return index;
}

#if TARGET_OS_OSX
unsigned parcel_link_index(const char *ip) {
    return interfaceIndex(ip);
}

int parcel_bound_if(int fd, unsigned index) {
    return setsockopt(fd, IPPROTO_IP, IP_BOUND_IF, &index, sizeof index);
}
#endif

static bool peerWiFi(unsigned index, nw_interface_t iface) {
    struct ifreq req = {0};
    if (!index) return false;
    if (!if_indextoname(index, req.ifr_name)) {
        const char *name = iface ? nw_interface_get_name(iface) : NULL;
        if (!name || strlcpy(req.ifr_name, name, IFNAMSIZ) >= IFNAMSIZ) return false;
    }
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd >= 0) {
        int result = ioctl(fd, SIOCGIFFUNCTIONALTYPE, &req);
        bool direct = !result && req.ifr_ifru.ifru_functional_type == IFRTYPE_FUNCTIONAL_WIFI_AWDL;
        if (!direct && iface && nw_interface_get_type(iface) == nw_interface_type_wifi)
            direct = !ioctl(fd, SIOCGIFDIRECTLINK, &req) && req.ifr_ifru.ifru_is_directlink;
        close(fd);
        if (direct) return true;
    }
    // Some sandboxes deny interface queries. Only accept known peer Wi-Fi names.
    return !strncmp(req.ifr_name, "awdl", 4) || !strncmp(req.ifr_name, "p2p", 3) ||
           !strncmp(req.ifr_name, "nan", 3);
}

static unsigned peerInterface(nw_path_t path) {
    if (!path) return 0;
    nw_endpoint_t local = nw_path_copy_effective_local_endpoint(path);
    const struct sockaddr *addr = local ? nw_endpoint_get_address(local) : NULL;
    unsigned scope = addr && addr->sa_family == AF_INET6 ?
        ((const struct sockaddr_in6 *)addr)->sin6_scope_id : 0;
    __block nw_interface_t selected = nil;
    nw_path_enumerate_interfaces(path, ^bool(nw_interface_t iface) {
        if (!scope || nw_interface_get_index(iface) == scope) selected = iface;
        return !selected;
    });
    unsigned index = selected ? nw_interface_get_index(selected) : scope;
    return peerWiFi(index, selected) ? index : 0;
}

static void excludeLAN(nw_parameters_t params, unsigned index, dispatch_queue_t q, uint32_t timeout) {
    nw_parameters_prohibit_interface_type(params, nw_interface_type_wired);
    nw_parameters_prohibit_interface_type(params, nw_interface_type_cellular);
    nw_parameters_prohibit_interface_type(params, nw_interface_type_loopback);
    nw_path_monitor_t monitor = nw_path_monitor_create();
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    __block nw_path_t current;
    nw_path_monitor_set_queue(monitor, q);
    nw_path_monitor_set_update_handler(monitor, ^(nw_path_t path) {
        current = path;
        dispatch_semaphore_signal(done);
    });
    nw_path_monitor_start(monitor);
    dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, MIN(timeout, 50u) * NSEC_PER_MSEC));
    dispatch_sync(q, ^{
        nw_path_monitor_cancel(monitor);
        // Prohibiting Wi-Fi as a type also disables peer-to-peer discovery.
        if (current) nw_path_enumerate_interfaces(current, ^bool(nw_interface_t iface) {
            unsigned i = nw_interface_get_index(iface);
            if ((i == index || nw_interface_get_type(iface) == nw_interface_type_wifi) && !peerWiFi(i, iface))
                nw_parameters_prohibit_interface(params, iface);
            return true;
        });
    });
}

static bool configure(int fd) {
    int one = 1, buffer = 256 << 10;
    setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &buffer, sizeof buffer);
    setsockopt(fd, SOL_SOCKET, SO_RCVBUF, &buffer, sizeof buffer);
    return fcntl(fd, F_SETFD, FD_CLOEXEC) == 0 &&
           fcntl(fd, F_SETFL, O_NONBLOCK) == 0 &&
           setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof one) == 0;
}

@interface ParcelPipe : NSObject {
    nw_connection_t connection;
    dispatch_source_t reader, writer, watchdog;
    dispatch_data_t pending;
    const void *bytes;
    size_t offset, length;
    int fd;
    bool sending, sentFin, receivedFin, writing;
}
- (int)start:(nw_connection_t)c queue:(dispatch_queue_t)q;
- (void)stop;
@end

@implementation ParcelPipe
- (void)stop {
    if (!connection) return;
    if (sentFin && receivedFin) nw_connection_cancel(connection);
    else nw_connection_force_cancel(connection);
    connection = nil;
    dispatch_source_cancel(watchdog);
    dispatch_source_cancel(reader);
    dispatch_source_cancel(writer);
    if (sending || sentFin) dispatch_resume(reader);
    if (!writing) dispatch_resume(writer);
    watchdog = reader = writer = nil;
    pending = nil;
}

- (void)upload {
    if (!connection || sending || sentFin) return;
    size_t capacity = MIN(chunk, MAX(4096ul, dispatch_source_get_data(reader)));
    void *buffer = malloc(capacity);
    if (!buffer) return [self stop];
    ssize_t n = read(fd, buffer, capacity);
    if (n < 0) {
        int error = errno;
        free(buffer);
        if (error != EAGAIN && error != EINTR) [self stop];
        return;
    }
    if (!n) free(buffer);
    dispatch_data_t data = n ? dispatch_data_create(buffer, n, NULL, DISPATCH_DATA_DESTRUCTOR_FREE) : nil;
    sending = true;
    dispatch_suspend(reader);
    nw_connection_send(connection, data, NW_CONNECTION_DEFAULT_STREAM_CONTEXT, !n, ^(nw_error_t error) {
        if (!self->connection) return;
        if (error) return [self stop];
        self->sending = false;
        if (n) dispatch_resume(self->reader);
        else {
            self->sentFin = true;
            if (self->receivedFin && !self->pending) [self stop];
        }
    });
}

- (void)download {
    if (!connection) return;
    while (offset < length) {
        ssize_t n = write(fd, (const char *)bytes + offset, length - offset);
        if (n > 0) { offset += n; continue; }
        if (n < 0 && errno == EINTR) continue;
        if (n < 0 && errno == EAGAIN) {
            if (!writing) dispatch_resume(writer);
            writing = true;
            return;
        }
        return [self stop];
    }
    if (writing) dispatch_suspend(writer);
    writing = false;
    pending = nil;
    if (receivedFin) {
        shutdown(fd, SHUT_WR);
        if (sentFin) [self stop];
        return;
    }
    nw_connection_receive(connection, 1, chunk,
        ^(dispatch_data_t data, nw_content_context_t context, bool last, nw_error_t error) {
            if (!self->connection) return;
            if (error) return [self stop];
            self->receivedFin = last && context && nw_content_context_get_is_final(context);
            self->length = self->offset = 0;
            if (data) self->pending = dispatch_data_create_map(data, &self->bytes, &self->length);
            [self download];
        });
}

- (int)start:(nw_connection_t)c queue:(dispatch_queue_t)q {
    int pair[2];
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, pair)) return -1;
    if (!configure(pair[0]) || !configure(pair[1])) {
        close(pair[0]);
        close(pair[1]);
        return -1;
    }
    fd = pair[0];
    connection = c;
    reader = dispatch_source_create(DISPATCH_SOURCE_TYPE_READ, fd, 0, q);
    writer = dispatch_source_create(DISPATCH_SOURCE_TYPE_WRITE, fd, 0, q);
    watchdog = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, q);
    __weak ParcelPipe *weak = self;
    dispatch_source_set_event_handler(reader, ^{ [weak upload]; });
    dispatch_source_set_event_handler(writer, ^{
        ParcelPipe *pipe = weak;
        if (pipe && pipe->writing) [pipe download];
    });
    int owned = fd;
    __block int remaining = 2;
    dispatch_block_t release = ^{ if (!--remaining) close(owned); };
    dispatch_source_set_cancel_handler(reader, release);
    dispatch_source_set_cancel_handler(writer, release);
    // A dropped Tokio socket may leave a network send outstanding under backpressure.
    dispatch_source_set_timer(watchdog, dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC),
                              NSEC_PER_SEC, 100 * NSEC_PER_MSEC);
    dispatch_source_set_event_handler(watchdog, ^{
        struct sockaddr_storage addr;
        socklen_t len = sizeof addr;
        if (getpeername(owned, (struct sockaddr *)&addr, &len) < 0 && errno != EINTR) [weak stop];
    });
    dispatch_resume(watchdog);
    dispatch_resume(reader);
    [self download];
    return pair[1];
}
@end

int parcel_direct(const char *service, bool incoming, uint16_t count, int *out,
                  uint32_t timeout_ms, const char *lan_ip, bool trial, bool warm,
                  bool (*cancelled)(const void *), const void *context) {
    if (!service || !*service || strlen(service) > 63 || !count || count > 32 || !out || !timeout_ms) return 0;
    @autoreleasepool {
        uint64_t deadline = clock_gettime_nsec_np(CLOCK_UPTIME_RAW) + (uint64_t)timeout_ms * NSEC_PER_MSEC;
        dispatch_queue_t q = dispatch_queue_create("dev.parcel.bulk", DISPATCH_QUEUE_SERIAL);
        nw_parameters_t params = nw_parameters_create_secure_tcp(NW_PARAMETERS_DISABLE_PROTOCOL,
            ^(nw_protocol_options_t tcp) { nw_tcp_options_set_no_delay(tcp, true); });
        nw_parameters_set_include_peer_to_peer(params, true);
        unsigned excluded = interfaceIndex(lan_ip);
        if (trial && !excluded) return 0;
        excludeLAN(params, excluded, q, timeout_ms);
        dispatch_semaphore_t done = dispatch_semaphore_create(0);
        NSMutableArray *connections = [NSMutableArray arrayWithCapacity:count];
        NSMutableIndexSet *waiting = incoming ? nil : [NSMutableIndexSet indexSet];
        NSMutableArray<ParcelPipe *> *pipes = [NSMutableArray arrayWithCapacity:count];
        NSMutableArray<NSNumber *> *descriptors = [NSMutableArray arrayWithCapacity:count];
        __block bool finished = false, failed = false;
        __block unsigned selected = 0;
        __block dispatch_block_t launchMore = nil;
        dispatch_block_t fail = ^{
            failed = true;
            dispatch_semaphore_signal(done);
        };
        void (^attach)(nw_connection_t) = ^(nw_connection_t c) {
            if (finished || failed || connections.count >= count) return nw_connection_cancel(c);
            NSUInteger lane = connections.count;
            [connections addObject:c];
            ParcelPipe *pipe = [ParcelPipe new];
            [pipes addObject:pipe];
            __weak nw_connection_t weak = c;
            __block bool started = false;
            nw_connection_set_queue(c, q);
            nw_connection_set_state_changed_handler(c, ^(nw_connection_state_t state, __unused nw_error_t error) {
                if (state == nw_connection_state_failed || state == nw_connection_state_cancelled) {
                    [pipe stop];
                    if (!finished) fail();
                }
                if (finished || failed || started) return;
                if (state == nw_connection_state_waiting) [waiting addIndex:lane];
                else [waiting removeIndex:lane];
                if (state != nw_connection_state_ready) return;
                started = true;
                nw_connection_t ready = weak;
                nw_path_t path = ready ? nw_connection_copy_current_path(ready) : nil;
                unsigned index = peerInterface(path);
                if (!index || (trial && selected && selected != index)) return fail();
                selected = index;
                int stream = [pipe start:ready queue:q];
                if (stream < 0) return fail();
                [descriptors addObject:@(stream)];
                if (descriptors.count == count) dispatch_semaphore_signal(done);
                else if (launchMore) launchMore();
            });
            nw_connection_start(c);
        };
        nw_listener_t listener = nil;
        nw_browser_t browser = nil;
        if (incoming) {
            nw_parameters_set_local_only(params, true);
            listener = nw_listener_create(params);
            nw_advertise_descriptor_t ad = nw_advertise_descriptor_create_bonjour_service(service, serviceType, "local.");
            if (!listener || !ad) return 0;
            nw_advertise_descriptor_set_no_auto_rename(ad, true);
            nw_listener_set_queue(listener, q);
            nw_listener_set_advertise_descriptor(listener, ad);
            nw_listener_set_new_connection_limit(listener, count);
            nw_listener_set_new_connection_handler(listener, attach);
            nw_listener_set_state_changed_handler(listener, ^(nw_listener_state_t state, __unused nw_error_t error) {
                if (state == nw_listener_state_failed) fail();
            });
            nw_listener_start(listener);
        } else {
            nw_endpoint_t endpoint = nw_endpoint_create_bonjour_service(service, serviceType, "local.");
            if (!endpoint) return 0;
            dispatch_sync(q, ^{
                launchMore = ^{
                    NSUInteger window = MIN(4u, count);
                    while (!failed && !finished && connections.count < count &&
                           connections.count - descriptors.count < window) {
                        nw_connection_t c = nw_connection_create(endpoint, params);
                        if (!c) return fail();
                        attach(c);
                    }
                };
                if (!warm) launchMore();
            });
            NSString *target = [NSString stringWithUTF8String:service];
            nw_browse_descriptor_t query = nw_browse_descriptor_create_bonjour_service(serviceType, "local.");
            browser = query ? nw_browser_create(query, params) : nil;
            if (browser) {
                nw_browser_set_queue(browser, q);
                nw_browser_set_browse_results_changed_handler(browser,
                    ^(__unused nw_browse_result_t old, nw_browse_result_t result, __unused bool last) {
                        if (!result || finished || failed) return;
                        nw_endpoint_t found = nw_browse_result_copy_endpoint(result);
                        const char *name = found ? nw_endpoint_get_bonjour_service_name(found) : NULL;
                        if (!name || strcmp(name, target.UTF8String)) return;
                        if (!connections.count && launchMore) launchMore();
                        [waiting enumerateIndexesUsingBlock:^(NSUInteger lane, __unused BOOL *stop) {
                            nw_connection_restart(connections[lane]);
                        }];
                        [waiting removeAllIndexes];
                    });
                nw_browser_start(browser);
            }
            if (warm) {
                // A named resolve can succeed before the browser's first batch.
                dispatch_after(dispatch_time(DISPATCH_TIME_NOW, browser ? 350 * NSEC_PER_MSEC : 0), q, ^{
                    if (launchMore && !connections.count) launchMore();
                });
            }
        }
        bool timedOut = true;
        while (!cancelled(context)) {
            uint64_t now = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
            if (now >= deadline) break;
            uint64_t interval = MIN(deadline - now, 50 * NSEC_PER_MSEC);
            if (!dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, interval))) {
                timedOut = false;
                break;
            }
        }
        __block int result = 0;
        dispatch_sync(q, ^{
            finished = true;
            launchMore = nil;
            if (listener) nw_listener_cancel(listener);
            if (browser) nw_browser_cancel(browser);
            if (!timedOut && !failed && descriptors.count == count) {
                for (unsigned i = 0; i < count; ++i) out[i] = descriptors[i].intValue;
                result = 1;
            } else {
                for (ParcelPipe *pipe in pipes) [pipe stop];
                for (nw_connection_t c in connections) nw_connection_cancel(c);
                for (NSNumber *fd in descriptors) close(fd.intValue);
            }
        });
        return result;
    }
}
