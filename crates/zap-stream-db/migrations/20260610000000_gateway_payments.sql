create table gateway_payment
(
    gateway_id   varchar(64) not null primary key,
    payment_hash binary(32)  not null,
    reference    varchar(64) not null,
    status       varchar(16) not null default 'pending',
    constraint fk_gateway_payment_payment
        foreign key (payment_hash) references payment (payment_hash)
);

create index ix_gateway_payment_status on gateway_payment (status);
create index ix_gateway_payment_hash on gateway_payment (payment_hash);

create table gateway_event
(
    event_id   varchar(128) not null primary key,
    gateway_id varchar(64)  not null,
    event_type varchar(64)  not null,
    created    timestamp    not null default current_timestamp
);
